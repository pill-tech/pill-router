//! Antigravity quota poller.
//!
//! Antigravity meters models in dynamic families (`claude_gpt`, `gemini_argon`,
//! `gemini`, ...), each with a 5h and a 7d window. These payload shapes are accepted:
//! - `{"families": {"<family>": {"five_hour": {...}, "seven_day": {...}, "status": "...", "models": {...}}}}`
//! - `{"quotas": [{"family", "window": "5h"|"7d", "used_percent" | "remaining_fraction", "reset_time", "status"}]}`
//! - Cloud Code quota summaries: `{"groups": [{"displayName", "buckets": [{"bucketId",
//!   "window": "weekly"|"5h", "remainingFraction", "resetTime", "disabled"}]}]}`, a
//!   top-level `{"buckets": [...]}`, or a bare array of groups or buckets. A disabled
//!   5h bucket means the 5h window does not currently apply: when the family's
//!   weekly window is spent (or not reported) it counts as exhausted until the
//!   weekly reset; while the weekly window still has room it is skipped. A
//!   disabled weekly bucket is skipped.
//! - `{"models": {"<model>": {"family"?, "quotaInfo": {"remainingFraction", "resetTime"}}}}`
//!   (per-model entries are aggregated into their family's 5h bucket; this
//!   payload only carries whichever window currently limits the model).
//!
//! `VALIDATION_REQUIRED` anywhere in a family's status marks that family's
//! buckets ineligible; at the top level it flags the whole account.
//!
//! Internal completion models (`tab_*`, and unrecommended models of no known
//! family) are not agent quota and are skipped.
//!
//! **Compliance:** Antigravity completions are strictly ACP-only (never
//! `http_oauth_enabled`). Quota is read, in this order:
//! 1. an optional configured status command (`pollers.antigravity_status_command`,
//!    run in the account's isolated home with a scrubbed environment, printing
//!    one of the JSON shapes above). When set it is the only source;
//! 2. unless `pollers.antigravity_quota_summary = false`, the read-only Cloud
//!    Code quota summary (`POST /v1internal:retrieveUserQuotaSummary`, plus
//!    `/v1internal:loadCodeAssist` on every poll for the plan, validation state
//!    and the project), queried with the account's own token on both of
//!    Google's endpoints (or only
//!    `pollers.antigravity_quota_base_url`) and merged. This is the only source
//!    of the weekly windows. When it omits the Gemini buckets (Google hides
//!    them from older hub versions) the missing families come from an ACP
//!    probe. A 401 renews the token once (plain `grant_type=refresh_token`);
//!    a renewed token that is still refused pauses the summary for that token
//!    for [`SUMMARY_REJECTED_COOLDOWN`]. For a Google Workspace plan (`ws-*`),
//!    unless `pollers.antigravity_workspace_user_quota = false`, the read-only
//!    per-model quota (`POST /v1internal:retrieveUserQuota {project}`) is also
//!    asked of the endpoints whose `loadCodeAssist` named that plan: its Gemini
//!    models become the plan's real Gemini windows when the summary meters no
//!    Gemini (see [`user_quota_buckets`]); third-party models keep their
//!    [`PLAN_NOT_INCLUDED`] marker. What these answers say beyond the windows
//!    (credits, Google's quota note, model availability, Google's own banked
//!    resets) is kept as display-only [`AntigravityPlanDetails`], and a
//!    Workspace plan's raw answers are logged at debug level, redacted
//!    ([`redact_dump`]);
//! 3. when the summary is unavailable or empty, an ACP probe of the configured
//!    Antigravity ACP server: started with `--debug` in a short-lived private
//!    home holding only its settings and token, it gets `initialize` and
//!    `session/new` (never a prompt) and is stopped as soon as the session
//!    exists. The server logs the plan it loaded (`loadCodeAssist response:`)
//!    and the model quota it fetched (`CCPA fetchAvailableModels raw response:`)
//!    on stderr, which is read here. The account's stored weekly windows that
//!    have not reset yet are kept, and when the account's summary layout has a
//!    `gemini` family but no `gemini_argon`, the probe's `gemini_argon` window
//!    is folded into `gemini`, so a summary outage neither drops a weekly lock
//!    nor moves Gemini between families;
//! 4. otherwise passive harness-observed state.
//!
//! Every poll, a status-command one included, also makes sure the account
//! has a Cloud Code project (`cloudaicompanionProject`): the one
//! `loadCodeAssist` names, else the stored one, else one discovered (with
//! the account's token, renewed first when it is expiring) with
//! `loadCodeAssist` and, for an account never onboarded,
//! `/v1internal:onboardUser` (see [`discover_antigravity_project`]). It is
//! persisted in the account meta and
//! `acp_token.json` ([`crate::antigravity_project`]); an account without one
//! is reported `needs_signin` (Cloud Code has none for it) or `error`
//! (unknown for now), never healthy.

use async_trait::async_trait;
use pill_router_core::catalog::DiscoveredEntry;
use pill_router_core::config::{AccountConfig, find_on_path};
use pill_router_core::provider::antigravity_family;
use pill_router_core::quota::{
    ANTIGRAVITY_CLAUDE_GPT, AntigravityPlanDetails, BucketKey, BucketKind, ModelAvailability,
    ModelQuota, PlanBankedReset, PlanCredit, PlanNotice, QuotaBucket, VALIDATION_REQUIRED,
    is_plan_not_included, is_workspace_plan_tier, plan_not_included_marker,
};
use pill_router_core::{ConfigStore, Database, OAuthCredential, SubscriptionProvider, Vault};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

use super::{
    PollError, PollResult, QuotaPoller, antigravity_client_version, antigravity_user_agent,
    error_summary,
};
use crate::error::AcpError;
use crate::harness::{
    ANTIGRAVITY_ACP_DIR, ANTIGRAVITY_TOKEN_FILE, MAX_HARNESS_LINE, account_home,
    materialize_credential_with, provider_command, read_capped_line,
    renew_expiring_antigravity_token, renew_rejected_antigravity_token, write_antigravity_settings,
};
use crate::protocol::{PROTOCOL_VERSION, methods};
use crate::signin::SigninSettings;
use crate::util::{first, num, parse_time};

/// Usage at or above which an Antigravity window counts as spent. Google
/// reports the remaining fraction as a float and refuses every turn ("Usage
/// Limit Reached") while a sub-1% sliver is still shown as left.
pub const NEAR_EXHAUSTED_USED_PCT: f64 = 99.0;

fn used_of(w: &Value) -> Option<f64> {
    let finite = |keys: &[&str]| num(first(w, keys)).filter(|v| v.is_finite());
    let used = match finite(&["used_percent", "used_pct", "utilization"]) {
        Some(u) => u,
        None => (1.0 - finite(&["remaining_fraction", "remainingFraction"])?) * 100.0,
    }
    .clamp(0.0, 100.0);
    Some(if used >= NEAR_EXHAUSTED_USED_PCT {
        100.0
    } else {
        used
    })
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

/// Internal completion models (tab completion, jump prediction) share the
/// quota payload but are not agent models: a `tab_*` key, or a model the server
/// does not recommend that falls in no known family.
fn internal_model(model: &str, m: &Value, explicit_family: Option<&str>) -> bool {
    if model.to_ascii_lowercase().starts_with("tab_") {
        return true;
    }
    explicit_family.is_none()
        && m.get("recommended").and_then(Value::as_bool) == Some(false)
        && antigravity_family(model) == "other"
}

/// Lowercase alphanumeric words of `t` (`gemini-weekly` -> `gemini`, `weekly`).
fn words(t: &str) -> Vec<String> {
    t.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// The window a quota-summary label names (`gemini-weekly`, `Five Hour Limit Remaining`).
fn window_in_text(t: &str) -> Option<BucketKind> {
    let w = words(t);
    let has = |x: &str| w.iter().any(|y| y == x);
    if has("weekly") || has("week") || has("7d") || has("sevenday") || (has("seven") && has("day"))
    {
        Some(BucketKind::FamilySevenDay)
    } else if has("5h") || has("fivehour") || has("hourly") || (has("five") && has("hour")) {
        Some(BucketKind::FamilyFiveHour)
    } else {
        None
    }
}

/// Words that only describe a window or the bucket itself, never a family.
const WINDOW_WORDS: &[&str] = &[
    "weekly",
    "week",
    "7d",
    "sevenday",
    "seven",
    "day",
    "days",
    "5h",
    "fivehour",
    "five",
    "hour",
    "hours",
    "hourly",
    "limit",
    "limits",
    "remaining",
    "quota",
    "bucket",
    "models",
    "model",
];

/// A known Antigravity family named in `t`. `argon` is checked before
/// `gemini` (`gemini-argon` is the flagship family, not plain `gemini`).
fn known_family(t: &str) -> Option<&'static str> {
    let w = words(t);
    let any = |f: &dyn Fn(&str) -> bool| w.iter().any(|x| f(x));
    if any(&|x| x.contains("argon")) {
        Some("gemini_argon")
    } else if any(&|x| x.contains("gemini")) {
        Some("gemini")
    } else if any(&|x| {
        x == "3p" || x.contains("claude") || x.contains("gpt") || x == "anthropic" || x == "openai"
    }) {
        Some("claude_gpt")
    } else {
        None
    }
}

/// `t` without window words, as a family slug (`[a-z0-9_]`), when anything is left.
fn family_slug(t: &str) -> Option<String> {
    let core: Vec<String> = words(t)
        .into_iter()
        .filter(|w| !WINDOW_WORDS.contains(&w.as_str()) && w != "and")
        .collect();
    (!core.is_empty()).then(|| core.join("_"))
}

/// The family of a quota-summary bucket: from its `bucketId`, else its group's
/// name (never the group's model list, which may name other families' models).
fn summary_family(bucket: &Value, group: Option<&Value>) -> Option<String> {
    let id = first(bucket, &["bucketId", "bucket_id", "id"]).and_then(Value::as_str);
    let group_name = group
        .and_then(|g| {
            first(
                g,
                &["displayName", "display_name", "name", "groupId", "group_id"],
            )
        })
        .and_then(Value::as_str);
    if let Some(f) = first(bucket, &["family", "quota_family"]).and_then(Value::as_str) {
        return Some(f.to_string());
    }
    let id_core = id.and_then(family_slug);
    id_core
        .as_deref()
        .and_then(known_family)
        .or_else(|| group_name.and_then(known_family))
        .map(str::to_string)
        .or(id_core)
        .or_else(|| group_name.and_then(family_slug))
}

/// The window of a quota-summary bucket: `window`, else its id, else its name.
fn summary_window(bucket: &Value) -> Option<BucketKind> {
    if let Some(k) = first(bucket, &["window", "period"])
        .and_then(Value::as_str)
        .and_then(|w| window_kind(w).or_else(|| window_in_text(w)))
    {
        return Some(k);
    }
    ["bucketId", "bucket_id", "id", "displayName", "display_name"]
        .iter()
        .filter_map(|k| bucket.get(*k).and_then(Value::as_str))
        .find_map(window_in_text)
}

/// `(group, bucket)` pairs of a quota-summary payload: `groups[].buckets[]`,
/// top-level `buckets[]`, or a bare array of groups / buckets.
fn summary_entries(v: &Value) -> Vec<(Option<&Value>, &Value)> {
    /// Each group's buckets; with `bare`, an item without buckets is a bucket.
    fn groups<'a>(gs: &'a [Value], bare: bool, out: &mut Vec<(Option<&'a Value>, &'a Value)>) {
        for g in gs {
            match g.get("buckets") {
                Some(Value::Array(bs)) => out.extend(bs.iter().map(|b| (Some(g), b))),
                _ if bare && g.is_object() => out.push((None, g)),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    match v {
        Value::Array(items) => groups(items, true, &mut out),
        _ => {
            if let Some(Value::Array(gs)) = v.get("groups") {
                groups(gs, false, &mut out);
            }
            if let Some(Value::Array(bs)) = v.get("buckets") {
                out.extend(bs.iter().map(|b| (None, b)));
            }
        }
    }
    out
}

/// Buckets of a quota-summary payload (see the module docs), with the
/// families any `VALIDATION_REQUIRED` status blocks.
fn summary_buckets(v: &Value, blocked: &mut BTreeMap<String, bool>) -> Vec<QuotaBucket> {
    struct Entry {
        key: BucketKey,
        used: f64,
        resets: Option<chrono::DateTime<chrono::Utc>>,
        /// A disabled 5h window (Google: "the 5-hour limit does not
        /// currently apply"; its remaining fraction then reads 1).
        disabled: bool,
    }
    let mut entries: Vec<Entry> = Vec::new();
    for (group, b) in summary_entries(v) {
        let (Some(fam), Some(kind)) = (summary_family(b, group), summary_window(b)) else {
            continue;
        };
        if mentions_validation(b) || group.is_some_and(mentions_validation) {
            blocked.insert(fam.clone(), true);
        }
        let disabled = b.get("disabled").and_then(Value::as_bool) == Some(true);
        if disabled && kind.is_weekly() {
            continue;
        }
        let resets = resets_of(b);
        let used = if disabled {
            // Decided below, against the family's weekly window.
            Some(100.0)
        } else {
            // A zero remaining fraction may be left out of the JSON: a bucket
            // with a reset time and no fraction is exhausted.
            used_of(b).or_else(|| resets.map(|_| 100.0))
        };
        let Some(used) = used else { continue };
        entries.push(Entry {
            key: BucketKey::scoped(kind, fam),
            used,
            resets,
            disabled,
        });
    }
    // The family's weekly windows: (most used, latest reset). Disabled
    // weekly buckets never made it into `entries`.
    let weekly = |fam: &Option<String>| {
        let mut used: Option<f64> = None;
        let mut reset = None;
        for e in entries
            .iter()
            .filter(|e| e.key.kind == BucketKind::FamilySevenDay && &e.key.scope == fam)
        {
            used = Some(used.map_or(e.used, |u| u.max(e.used)));
            reset = reset.max(e.resets);
        }
        (used, reset)
    };
    let buckets: Vec<QuotaBucket> = entries
        .iter()
        .filter_map(|e| {
            if !e.disabled {
                return Some(QuotaBucket::new(e.key.clone(), e.used, e.resets));
            }
            let (week_used, week_reset) = weekly(&e.key.scope);
            // The weekly window still has room: the 5h window does not
            // apply right now and must not block the family.
            if week_used.is_some_and(|u| u < 100.0) {
                return None;
            }
            // Weekly spent (or not reported): blocked until the weekly reset.
            Some(QuotaBucket::new(
                e.key.clone(),
                100.0,
                e.resets.max(week_reset),
            ))
        })
        .collect();
    merge_antigravity_buckets([buckets])
}

/// Merge bucket lists (e.g. from several Cloud Code endpoints) into one list,
/// ordered by key. Per key a live bucket (no reset time, or one still ahead)
/// wins over one whose reset has already passed; between two live or two
/// expired ones the most used wins (its reset time with it; between equally
/// used ones the later reset, so an answer never frees capacity early). A key
/// any list marks ineligible stays ineligible.
pub fn merge_antigravity_buckets(
    lists: impl IntoIterator<Item = Vec<QuotaBucket>>,
) -> Vec<QuotaBucket> {
    merge_antigravity_buckets_at(lists, chrono::Utc::now())
}

/// [`merge_antigravity_buckets`] as of `now`.
pub fn merge_antigravity_buckets_at(
    lists: impl IntoIterator<Item = Vec<QuotaBucket>>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<QuotaBucket> {
    let live = |x: &QuotaBucket| x.resets_at.is_none_or(|r| r > now);
    let mut by: BTreeMap<BucketKey, QuotaBucket> = BTreeMap::new();
    for b in lists.into_iter().flatten() {
        let Some(cur) = by.get_mut(&b.key) else {
            by.insert(b.key.clone(), b);
            continue;
        };
        let blocked = [&*cur, &b]
            .into_iter()
            .find(|x| !x.eligible)
            .map(|x| x.ineligible_reason.clone());
        let later = match (b.resets_at, cur.resets_at) {
            (Some(n), Some(c)) => n > c,
            (Some(_), None) => true,
            _ => false,
        };
        let replace = match (live(&b), live(cur)) {
            (true, false) => true,
            (false, true) => false,
            _ => b.used_pct > cur.used_pct || (b.used_pct == cur.used_pct && later),
        };
        if replace {
            *cur = b;
        }
        if let Some(reason) = blocked {
            cur.eligible = false;
            cur.ineligible_reason = reason;
        }
    }
    by.into_values().collect()
}

/// Whether `buckets` report any Gemini family.
fn has_gemini(buckets: &[QuotaBucket]) -> bool {
    buckets
        .iter()
        .any(|b| is_gemini_family(b.key.scope.as_deref()))
}

/// Whether a bucket scope names a Gemini quota family (`gemini`, or the
/// flagship `gemini_argon`).
pub(crate) fn is_gemini_family(scope: Option<&str>) -> bool {
    matches!(scope, Some("gemini" | "gemini_argon"))
}

/// `buckets` with every `gemini_argon` window counted as `gemini` (the
/// quota summary's single "Gemini Models" group), merged per key.
fn fold_argon_into_gemini(
    buckets: Vec<QuotaBucket>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<QuotaBucket> {
    let folded = buckets
        .into_iter()
        .map(|mut b| {
            if b.key.scope.as_deref() == Some("gemini_argon") {
                b.key = BucketKey::scoped(b.key.kind, "gemini");
            }
            b
        })
        .collect();
    merge_antigravity_buckets_at([folded], now)
}

/// The quota summary's buckets plus the probe's buckets of every family the
/// summary did not report (the probe's `gemini_argon` folded into `gemini`
/// unless the summary has a `gemini_argon` family of its own).
fn fill_missing_families(
    summary: Vec<QuotaBucket>,
    probe: Vec<QuotaBucket>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<QuotaBucket> {
    let families: BTreeSet<Option<String>> = summary.iter().map(|b| b.key.scope.clone()).collect();
    let probe = if families.contains(&Some("gemini_argon".to_string())) {
        probe
    } else {
        fold_argon_into_gemini(probe, now)
    };
    let extra: Vec<QuotaBucket> = probe
        .into_iter()
        .filter(|b| !families.contains(&b.key.scope))
        .collect();
    merge_antigravity_buckets_at([summary, extra], now)
}

/// ACP probe buckets laid out like the account's stored (summary) buckets:
/// stored weekly windows that have not reset yet and that the probe does not
/// report are kept, and when the stored layout has `gemini` but no
/// `gemini_argon`, the probe's `gemini_argon` windows count as `gemini`.
/// A stored layout with a plan exclusion and no Gemini window is the
/// unmetered summary's: the probe's Gemini windows are dropped too, so an
/// outage never shows a metered-looking Gemini reading.
fn preserve_summary_layout(
    prior: &[QuotaBucket],
    probe: Vec<QuotaBucket>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<QuotaBucket> {
    let stored = |f: &str| prior.iter().any(|b| b.key.scope.as_deref() == Some(f));
    let unmetered = prior.iter().any(is_plan_not_included) && !has_gemini(prior);
    let probe: Vec<QuotaBucket> = if unmetered {
        probe
            .into_iter()
            .filter(|b| !is_gemini_family(b.key.scope.as_deref()))
            .collect()
    } else {
        probe
    };
    let probe = if stored("gemini") && !stored("gemini_argon") {
        fold_argon_into_gemini(probe, now)
    } else {
        probe
    };
    let weekly: Vec<QuotaBucket> = prior
        .iter()
        .filter(|b| {
            b.key.kind == BucketKind::FamilySevenDay
                && b.resets_at.is_some_and(|r| r > now)
                && !probe.iter().any(|p| p.key == b.key)
        })
        .cloned()
        .collect();
    let excluded: Vec<QuotaBucket> = prior
        .iter()
        .filter(|b| is_plan_not_included(b))
        .cloned()
        .collect();
    let mut out = merge_antigravity_buckets_at([probe, weekly], now);
    // A family the plan excludes stays excluded while the summary is out:
    // an ACP probe never turns pay-as-you-go models into quota.
    for m in excluded {
        out.retain(|b| b.key.scope != m.key.scope);
        out.push(m);
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

/// Every group object of a quota-summary payload (`groups[]`, or a bare
/// array of groups), with or without buckets.
fn summary_groups(v: &Value) -> Vec<&Value> {
    let list = match v {
        Value::Array(items) => Some(items),
        _ => match v.get("groups") {
            Some(Value::Array(gs)) => Some(gs),
            _ => None,
        },
    };
    list.into_iter()
        .flatten()
        .filter(|g| g.is_object() && (g.get("buckets").is_some() || group_name(g).is_some()))
        .collect()
}

/// A quota-summary group's name (`displayName`, `name`, `groupId`).
fn group_name(g: &Value) -> Option<&str> {
    first(
        g,
        &["displayName", "display_name", "name", "groupId", "group_id"],
    )
    .and_then(Value::as_str)
}

/// A quota-summary group's whole text (name and description), lowercase.
fn group_text(g: &Value) -> String {
    [
        "displayName",
        "display_name",
        "name",
        "groupId",
        "group_id",
        "description",
    ]
    .iter()
    .filter_map(|k| g.get(*k).and_then(Value::as_str))
    .collect::<Vec<_>>()
    .join(" ")
    .to_ascii_lowercase()
}

/// Whether a quota-summary group is the Gemini group (by its name, else its
/// description).
fn is_gemini_group(g: &Value) -> bool {
    let fam = group_name(g).and_then(known_family).or_else(|| {
        g.get("description")
            .and_then(Value::as_str)
            .and_then(known_family)
    });
    is_gemini_family(fam)
}

/// Whether a quota-summary group carries no bucket at all.
fn group_has_no_buckets(g: &Value) -> bool {
    match g.get("buckets") {
        Some(Value::Array(bs)) => bs.is_empty(),
        Some(Value::Null) | None => true,
        Some(_) => false,
    }
}

/// A Gemini group that answers with no bucket: Google meters none of the
/// plan's Gemini use (a Workspace plan's Gemini).
fn has_unmetered_gemini_group(v: &Value) -> bool {
    summary_groups(v)
        .into_iter()
        .any(|g| is_gemini_group(g) && group_has_no_buckets(g))
}

/// A non-Gemini group with no bucket that names the third-party models
/// (third-party, Claude or GPT) and says they are outside the base quota and
/// billed pay-as-you-go (a Workspace plan's third-party models). An
/// overages note on any other group is not one.
fn has_pay_as_you_go_group(v: &Value) -> bool {
    summary_groups(v).into_iter().any(|g| {
        let t = group_text(g);
        let third_party = t.contains("third-party")
            || t.contains("third party")
            || words(&t).iter().any(|w| {
                w == "3p"
                    || w.contains("claude")
                    || w.contains("gpt")
                    || w == "anthropic"
                    || w == "openai"
            });
        !is_gemini_group(g)
            && group_has_no_buckets(g)
            && third_party
            && (t.contains("pay-as-you-go")
                || t.contains("pay as you go")
                || t.contains("not included in base quota"))
    })
}

/// A summary shaped like a Workspace plan's own answer: an unmetered Gemini
/// group next to a pay-as-you-go third-party group. No free plan answers so.
fn is_workspace_summary(v: &Value) -> bool {
    has_unmetered_gemini_group(v) && has_pay_as_you_go_group(v)
}

/// Whether a group's text names Gemini 4 Hydrogen as its only Gemini model:
/// the Starter Quota Google's prod endpoint shows a Workspace account, never
/// its own plan's quota.
fn hydrogen_only_group(g: &Value) -> bool {
    let t = group_text(g);
    t.contains("hydrogen") && !["neon", "carbon", "argon"].iter().any(|m| t.contains(m))
}

/// `v` without its Hydrogen-only groups ([`hydrogen_only_group`]).
fn without_hydrogen_only_groups(v: &Value) -> Value {
    let keep = |gs: &Vec<Value>| -> Vec<Value> {
        gs.iter()
            .filter(|g| !hydrogen_only_group(g))
            .cloned()
            .collect()
    };
    match v {
        Value::Array(items) => Value::Array(keep(items)),
        Value::Object(_) => {
            let mut out = v.clone();
            if let Some(Value::Array(gs)) = v.get("groups") {
                out["groups"] = Value::Array(keep(gs));
            }
            out
        }
        _ => v.clone(),
    }
}

/// A quota-summary poll: its result, and whether Gemini is unmetered on the
/// account's plan (the summary is then authoritative, see
/// [`merge_endpoint_summaries`]).
struct SummaryPoll {
    result: PollResult,
    unmetered: bool,
}

/// One endpoint's quota summary with the plan that endpoint's own
/// `loadCodeAssist` named (`None` when it did not answer).
struct EndpointSummary {
    tier: Option<String>,
    answer: Value,
}

/// Quota-summary answers of every endpoint, merged for the account's plan.
#[derive(Debug, Default)]
struct MergedSummary {
    buckets: Vec<QuotaBucket>,
    validation_required: bool,
    /// A plan tier a summary itself named.
    tier: Option<String>,
    /// Gemini is unmetered on this plan (Google reports a Gemini group with
    /// no bucket): authoritative, never filled from an ACP probe.
    unmetered: bool,
    /// Answers dropped because they answer for another plan.
    dropped: usize,
    /// The paid plan the answers stand for, when one does (see
    /// [`merge_endpoint_summaries`]); it wins over a free plan the primary
    /// endpoint named.
    plan: Option<String>,
    /// Indices of the endpoints whose answers were kept, in endpoint order.
    kept: Vec<usize>,
}

/// Merge the endpoints' quota summaries (endpoint order; `primary` is the
/// index of the endpoint whose `loadCodeAssist` named `plan_tier`; `stored`
/// is the plan the account last had, passed only while some endpoint named
/// no plan: see [`stored_plan_stand_in`]).
///
/// Google's two endpoints disagree on Google Workspace plans: the endpoint
/// Antigravity really uses names the paid plan and reports a Gemini group
/// with no bucket, while the prod endpoint names `free-tier` and reports the
/// Starter Quota's Hydrogen-only weekly bucket, which is not this plan's
/// quota. So:
/// - the plan is paid when any endpoint names a paid plan, when an endpoint
///   that named no plan answers with the Workspace shape (an unmetered Gemini
///   group next to a pay-as-you-go third-party group), or when the stored
///   plan standing in is paid ([`MergedSummary::plan`]);
/// - an endpoint naming a free plan while the plan is paid is dropped;
/// - on a Workspace plan (`ws-*`) an endpoint naming another plan is
///   dropped, and Hydrogen-only groups never count;
/// - once an endpoint reports an unmetered Gemini group, no endpoint that
///   did not confirm a paid plan (nor, when the primary endpoint is the
///   unmetered one, any other endpoint) adds Gemini buckets.
///
/// An unmetered Gemini group on a Workspace plan (or next to a third-party
/// group billed pay-as-you-go) makes the summary authoritative: no Gemini
/// bucket. The third-party family is marked [`PLAN_NOT_INCLUDED`] on a
/// Workspace plan with that summary or a pay-as-you-go third-party group,
/// and on any other plan only when a pay-as-you-go third-party group stands
/// in for it (no endpoint reported a third-party bucket).
/// The account's stored plan, standing in for the plan while some
/// endpoint's `loadCodeAssist` named none (it failed, or answered without
/// one): one endpoint's hiccup never turns a stored paid or Workspace plan
/// into the `free-tier` another endpoint names. When every endpoint named a
/// plan, theirs is the answer (a real downgrade shows).
fn stored_plan_stand_in<'a>(
    tiers: &[Option<String>],
    endpoints: usize,
    stored: Option<&'a str>,
) -> Option<&'a str> {
    let unnamed = tiers.len() < endpoints || tiers.iter().any(Option::is_none);
    stored.map(str::trim).filter(|t| unnamed && !t.is_empty())
}

fn merge_endpoint_summaries(
    plan_tier: Option<&str>,
    stored: Option<&str>,
    primary: Option<usize>,
    answers: Vec<(usize, EndpointSummary)>,
) -> MergedSummary {
    use crate::account_identity::is_unpaid_plan;
    let is_paid = |t: &str| !is_unpaid_plan(Some(t));
    let named_paid = plan_tier
        .into_iter()
        .chain(answers.iter().filter_map(|(_, s)| s.tier.as_deref()))
        .find(|t| is_paid(t));
    let plan = named_paid
        .or(stored.filter(|t| is_paid(t)))
        .map(str::to_string);
    let workspace_shape = answers
        .iter()
        .any(|(_, s)| s.tier.is_none() && is_workspace_summary(&s.answer));
    let paid = plan.is_some() || workspace_shape;
    let workspace = plan.as_deref().is_some_and(is_workspace_plan_tier);
    let same_plan = |t: &str| {
        let norm = |s: &str| s.trim().to_ascii_lowercase().replace('-', "_");
        plan.as_deref().is_some_and(|p| norm(p) == norm(t))
    };
    let mut out = MergedSummary {
        plan: plan.clone(),
        ..Default::default()
    };
    // Each kept answer, and whether its own endpoint confirmed a paid plan.
    let mut kept: Vec<(usize, bool, Value)> = Vec::new();
    for (i, s) in answers {
        let tier = s.tier.as_deref();
        let other_plan = paid && tier.is_some_and(|t| !is_paid(t));
        let unconfirmed = workspace && tier.is_some_and(|t| !same_plan(t));
        if other_plan || unconfirmed {
            out.dropped += 1;
            continue;
        }
        let v = if workspace {
            without_hydrogen_only_groups(&s.answer)
        } else {
            s.answer
        };
        out.kept.push(i);
        kept.push((i, tier.is_some_and(is_paid), v));
    }
    let unmetered_at: Vec<usize> = kept
        .iter()
        .filter(|(_, _, v)| has_unmetered_gemini_group(v))
        .map(|(i, _, _)| *i)
        .collect();
    let primary_unmetered = primary.is_some_and(|p| unmetered_at.contains(&p));
    let gemini_unmetered = paid && !unmetered_at.is_empty();
    let payg = kept.iter().any(|(_, _, v)| has_pay_as_you_go_group(v));
    let lists: Vec<Vec<QuotaBucket>> = kept
        .iter()
        .map(|(i, confirmed, v)| {
            let r = parse_antigravity_quota(v);
            out.validation_required |= r.validation_required;
            out.tier = out.tier.take().or(r.plan_tier);
            let unmetered_elsewhere = unmetered_at.iter().any(|u| u != i);
            let drop_gemini =
                (primary_unmetered && Some(*i) != primary) || (unmetered_elsewhere && !confirmed);
            if drop_gemini {
                r.buckets
                    .into_iter()
                    .filter(|b| !is_gemini_family(b.key.scope.as_deref()))
                    .collect()
            } else {
                r.buckets
            }
        })
        .collect();
    let mut buckets = merge_antigravity_buckets(lists);
    let gemini_metered = has_gemini(&buckets);
    out.unmetered = gemini_unmetered && !gemini_metered && (workspace || payg);
    let third_party_metered = buckets.iter().any(|b| {
        b.key.scope.as_deref() == Some(ANTIGRAVITY_CLAUDE_GPT) && !is_plan_not_included(b)
    });
    let excluded = (workspace && (out.unmetered || payg)) || (payg && !third_party_metered);
    if excluded {
        buckets.retain(|b| b.key.scope.as_deref() != Some(ANTIGRAVITY_CLAUDE_GPT));
        buckets.push(plan_not_included_marker(ANTIGRAVITY_CLAUDE_GPT));
        buckets.sort_by(|a, b| a.key.cmp(&b.key));
    }
    out.buckets = buckets;
    out
}

// ---- Plan details, per-model Workspace quota and redacted dumps ----

/// Longest free text kept from one plan detail.
const MAX_PLAN_TEXT: usize = 300;
/// Most entries kept per plan-detail list.
const MAX_PLAN_ENTRIES: usize = 64;
/// A per-model window resetting further out than this is not a 5h window.
const FIVE_HOUR_WINDOW_SLACK: chrono::Duration = chrono::Duration::minutes(5 * 60 + 15);

/// `s` with every word that could name a person or a secret (an email, a
/// token) replaced by `[redacted]`.
fn scrub_text(s: &str) -> String {
    s.split_inclusive(char::is_whitespace)
        .map(|w| {
            let word = w.trim_end_matches(char::is_whitespace);
            if sensitive_text(word) {
                format!("[redacted]{}", &w[word.len()..])
            } else {
                w.to_string()
            }
        })
        .collect()
}

/// Whether a string value may carry an email, a token or a project path.
fn sensitive_text(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.contains('@')
        || l.contains("%40")
        || l.starts_with("ya29.")
        || l.starts_with("1//")
        || l.starts_with("bearer ")
        || l.contains("projects/")
}

/// A trimmed, scrubbed, length-capped text value (`None` when blank).
fn plan_text(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty()).then(|| scrub_text(s).chars().take(MAX_PLAN_TEXT).collect())
}

/// A short identifier-like value (model id, state, credit type): kept only
/// when it carries nothing sensitive.
fn plan_word(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?.trim();
    (!s.is_empty() && !sensitive_text(s)).then(|| s.chars().take(MAX_PLAN_TEXT).collect())
}

/// What a `loadCodeAssist` answer (`assist`) and a quota summary
/// (`summary`) say about the plan beyond its windows (see
/// [`AntigravityPlanDetails`]). Display only.
fn plan_details_of(assist: Option<&Value>, summary: Option<&Value>) -> AntigravityPlanDetails {
    let mut d = AntigravityPlanDetails::default();
    if let Some(a) = assist {
        let paid = a.get("paidTier");
        let in_paid_or_top = |k: &str| paid.and_then(|p| p.get(k)).or_else(|| a.get(k));
        if let Some(Value::Array(cs)) = in_paid_or_top("availableCredits") {
            d.available_credits = cs
                .iter()
                .filter_map(|c| {
                    Some(PlanCredit {
                        credit_type: plan_word(c.get("creditType"))?,
                        amount: num(c.get("creditAmount")).filter(|v| v.is_finite()),
                        minimum_for_usage: num(first(
                            c,
                            &["minimumCreditAmountForUsage", "minimumUsableCreditAmount"],
                        ))
                        .filter(|v| v.is_finite()),
                    })
                })
                .take(MAX_PLAN_ENTRIES)
                .collect();
        }
        d.quota_access_override = in_paid_or_top("quotaAccessOverride")
            .map(|o| PlanNotice {
                label: plan_text(o.get("label")),
                description: plan_text(o.get("description")),
            })
            .filter(|n| n.label.is_some() || n.description.is_some());
        d.is_workspace_user = in_paid_or_top("isWorkspaceUser").and_then(Value::as_bool);
    }
    if let Some(s) = summary {
        if let Some(Value::Object(ms)) = s.get("modelAvailabilities") {
            d.model_availabilities = ms
                .iter()
                .filter(|(m, _)| !sensitive_text(m))
                .map(|(m, v)| ModelAvailability {
                    model: m.chars().take(MAX_PLAN_TEXT).collect(),
                    state: plan_word(v.get("state")),
                    explanation: plan_text(v.get("explanation")),
                })
                .take(MAX_PLAN_ENTRIES)
                .collect();
        }
        if let Some(Value::Array(rs)) = s.get("bankedResets") {
            d.banked_resets = rs
                .iter()
                .filter(|r| r.is_object())
                .map(|r| PlanBankedReset {
                    label: plan_text(r.get("displayLabel")),
                    expires_at: r.get("expireTime").and_then(parse_time),
                    claimable: r.get("claimable").and_then(Value::as_bool),
                    ineligible_reason: plan_word(r.get("ineligibleReason")),
                    remaining_count: num(r.get("remainingCount"))
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .map(|v| v.min(f64::from(u32::MAX)) as u32),
                })
                .take(MAX_PLAN_ENTRIES)
                .collect();
        }
    }
    d
}

/// The per-model windows of a `retrieveUserQuota` answer
/// (`buckets[]{modelId, remainingFraction, remainingAmount, resetTime,
/// tokenType}`), internal completion models left out.
fn user_quota_models(v: &Value) -> Vec<ModelQuota> {
    let Some(Value::Array(bs)) = v.get("buckets") else {
        return Vec::new();
    };
    bs.iter()
        .filter_map(|b| {
            let model = plan_word(first(b, &["modelId", "model_id", "model"]))?;
            if internal_model(&model, b, None) {
                return None;
            }
            Some(ModelQuota {
                used_pct: used_of(b),
                remaining_amount: num(b.get("remainingAmount")).filter(|v| v.is_finite()),
                resets_at: resets_of(b),
                token_type: plan_word(b.get("tokenType")),
                model,
            })
        })
        .take(MAX_PLAN_ENTRIES)
        .collect()
}

/// The Gemini family windows `retrieveUserQuota`'s per-model answer gives a
/// Workspace plan: each Gemini model counts in its family
/// ([`antigravity_family`]); a family takes its most used model and the
/// earliest reset. The answer names no window, so a family whose reset is
/// more than ~5h away is a weekly-class window and any other a 5h one. A
/// model with a reset but no remaining fraction is spent. Hydrogen (the
/// Starter Quota's model, never a Workspace plan's own) and third-party
/// models (never on a Workspace plan: their [`PLAN_NOT_INCLUDED`] marker
/// stays) give no window.
fn user_quota_buckets(
    models: &[ModelQuota],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<QuotaBucket> {
    let mut agg: BTreeMap<String, Agg> = BTreeMap::new();
    for m in models {
        let fam = antigravity_family(&m.model);
        if !is_gemini_family(Some(&fam)) || m.model.to_ascii_lowercase().contains("hydrogen") {
            continue;
        }
        let Some(used) = m.used_pct.or(m.resets_at.map(|_| 100.0)) else {
            continue;
        };
        let e = agg.entry(fam).or_default();
        e.used = e.used.max(used);
        e.resets = match (e.resets, m.resets_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    let mut out: Vec<QuotaBucket> = agg
        .into_iter()
        .map(|(fam, a)| {
            let kind = match a.resets {
                Some(r) if r - now <= FIVE_HOUR_WINDOW_SLACK => BucketKind::FamilyFiveHour,
                _ => BucketKind::FamilySevenDay,
            };
            QuotaBucket::new(BucketKey::scoped(kind, fam), a.used, a.resets)
        })
        .collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

/// `v` safe for a debug log: every value under a key naming a project, an
/// email, a token, a secret, an account or a user id, and every string that
/// looks like an email, a token or a project path, is `"[redacted]"`.
fn redact_dump(v: &Value) -> Value {
    const KEYS: &[&str] = &[
        "project",
        "email",
        "token",
        "secret",
        "credential",
        "password",
        "gaia",
        "account",
        "userid",
        "user_id",
        "resetid",
        "reset_id",
        "obfuscated",
        "name",
    ];
    // Plain labels and kinds, not people or secrets (a group's
    // `displayName`, a window's `tokenType`).
    const KEEP_KEYS: &[&str] = &[
        "displayname",
        "display_name",
        "tierdisplayname",
        "tokentype",
        "token_type",
    ];
    let redacted = || Value::String("[redacted]".into());
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, x)| {
                    let l = k.to_ascii_lowercase();
                    let hidden = !KEEP_KEYS.contains(&l.as_str())
                        && KEYS.iter().any(|s| l.contains(s))
                        && !x.is_boolean();
                    (k.clone(), if hidden { redacted() } else { redact_dump(x) })
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact_dump).collect()),
        Value::String(s) => Value::String(scrub_text(s)),
        _ => v.clone(),
    }
}

#[derive(Default)]
struct Agg {
    used: f64,
    resets: Option<chrono::DateTime<chrono::Utc>>,
}

/// The agent models a `{"models": {"<model>": {...}}}` payload lists
/// (`fetchAvailableModels`), for the model catalog: internal completion
/// models (`tab_*`, unrecommended models of no known family) are skipped,
/// `displayName` is kept, and Gemini image models (`imagen`, `banana`,
/// `-image`) are marked as image generation. `None` without such a map.
pub fn parse_antigravity_models(v: &Value) -> Option<Vec<DiscoveredEntry>> {
    let Value::Object(models) = v.get("models")? else {
        return None;
    };
    let mut out = Vec::new();
    for (model, m) in models {
        let explicit = first(m, &["family", "quota_family"]).and_then(Value::as_str);
        if internal_model(model, m, explicit) {
            continue;
        }
        let lower = model.to_ascii_lowercase();
        out.push(DiscoveredEntry {
            model_id: model.clone(),
            display_name: first(m, &["displayName", "display_name"])
                .and_then(Value::as_str)
                .map(str::to_string),
            image_generation: ["imagen", "banana", "-image"]
                .iter()
                .any(|x| lower.contains(x)),
            ..DiscoveredEntry::default()
        });
    }
    Some(out)
}

/// Parse an Antigravity quota payload.
pub fn parse_antigravity_quota(v: &Value) -> PollResult {
    let mut r = PollResult {
        models: parse_antigravity_models(v),
        ..PollResult::default()
    };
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

    for b in summary_buckets(v, &mut blocked) {
        push(
            &mut r,
            b.key.kind,
            b.key.scope.as_deref().unwrap_or_default(),
            b.used_pct,
            b.resets_at,
        );
    }

    if let Some(Value::Object(models)) = v.get("models") {
        let mut agg: BTreeMap<String, Agg> = BTreeMap::new();
        for (model, m) in models {
            let explicit = first(m, &["family", "quota_family"]).and_then(Value::as_str);
            if internal_model(model, m, explicit) {
                continue;
            }
            let fam = explicit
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

/// Google's Cloud Code endpoints Antigravity quota is read from; their
/// answers are merged.
pub const ANTIGRAVITY_QUOTA_ENDPOINTS: &[&str] = &[
    "https://daily-cloudcode-pa.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];
const QUOTA_SUMMARY_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
const LOAD_CODE_ASSIST_PATH: &str = "/v1internal:loadCodeAssist";
/// Read-only per-model quota, asked only for a Workspace plan
/// (`pollers.antigravity_workspace_user_quota`).
const USER_QUOTA_PATH: &str = "/v1internal:retrieveUserQuota";
/// Sets up the project of an account on a managed tier: changes the Google
/// account (see [`onboard_user`]).
const ONBOARD_USER_PATH: &str = "/v1internal:onboardUser";
/// Most `onboardUser` calls while its operation is still running.
const ONBOARD_ATTEMPTS: usize = 5;
/// Pause between `onboardUser` calls while its operation is still running.
const ONBOARD_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Per-request budget of a Cloud Code quota call (the ACP probe fallback
/// must still fit in the poll loop's Antigravity budget).
const QUOTA_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the quota summary is skipped for an account after it refused a
/// token pill-router had just renewed for it (each attempt would spend
/// another refresh grant). A different token (e.g. a new sign-in) ends it.
const SUMMARY_REJECTED_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Most Antigravity ACP probes running at once (each starts a server process).
pub const ANTIGRAVITY_PROBE_CONCURRENCY: usize = 2;
/// How long one ACP probe may take: the packaged server unpacks itself on a
/// cold start before it answers.
pub const ANTIGRAVITY_PROBE_TIMEOUT: Duration = Duration::from_secs(45);
/// Most stderr kept from one probe.
const MAX_PROBE_STDERR: usize = 4 * 1024 * 1024;
/// How long stderr is still read after `session/new` answered, for log lines
/// written just before the answer.
const STDERR_GRACE: Duration = Duration::from_millis(1500);

const MODELS_MARKERS: &[&str] = &[
    "CCPA fetchAvailableModels raw response:",
    "CCPA fetchAvailableModels (business) raw response:",
];
/// Common stem of [`MODELS_MARKERS`]: stderr is only parsed for quota JSON
/// once it has been seen.
const MODELS_MARKER_STEM: &str = "fetchAvailableModels";
const CODE_ASSIST_MARKER: &str = "loadCodeAssist response:";
/// Clear evidence the credential is gone: the server wants an interactive
/// login, or Google revoked the grant.
const SIGNIN_MARKERS: &[&str] = &["Launching browser login flow", "invalid_grant"];
/// Weak evidence: the server's own token refresh failed. With a token
/// pill-router just renewed or confirmed valid this is usually a transient
/// upstream error (e.g. a 5xx), so it only means a sign-in when the token was
/// not known to be fresh.
const WEAK_SIGNIN_MARKERS: &[&str] = &["RefreshError"];
/// Probe homes (`agq*`, holding a copy of the token) live here, inside the
/// data directory and private to its owner; leftovers from a crash are
/// removed when the poller starts.
const PROBE_HOMES_DIR: &str = "tmp/ag-probes";
const PROBE_HOME_PREFIX: &str = "agq";
/// One private scratch directory per probe slot, used as the probe's
/// `TMPDIR`. The packaged server writes throwaway files here (a fresh,
/// randomly named copy of its bundled resources on every start) and its Unix
/// sockets; none of it is reusable and none of it is a credential (those stay
/// in the probe home). Probes are stopped with SIGKILL, so the server never
/// cleans up: the slot is wiped when the poller starts, before each probe and
/// right after each probe exits. Kept short because macOS caps Unix socket
/// paths at 104 bytes; this is shorter than an account home's own `tmp`.
const PROBE_UNPACK_DIR: &str = "tmp/ag-unpack";

/// Token renewal before a probe (the same path the harness manager uses).
struct Renewal {
    db: Database,
    vault: Arc<Vault>,
    http: reqwest::Client,
}

pub struct AntigravityPoller {
    config: ConfigStore,
    data_dir: PathBuf,
    http: reqwest::Client,
    /// Cloud Code base URLs (`None`: `pollers.antigravity_quota_base_url`,
    /// else [`ANTIGRAVITY_QUOTA_ENDPOINTS`]; empty: no quota summary).
    quota_endpoints: Option<Vec<String>>,
    timeout: Duration,
    probe_timeout: Duration,
    renewal: Option<Renewal>,
    probes: Arc<tokio::sync::Semaphore>,
    /// Free unpack-directory slots (one per probe permit).
    unpack_slots: Arc<parking_lot::Mutex<Vec<usize>>>,
    /// Per account: until when the quota summary is skipped, and a
    /// fingerprint of the refused token (see [`SUMMARY_REJECTED_COOLDOWN`]).
    summary_cooldown: parking_lot::Mutex<HashMap<String, (Instant, u64)>>,
    /// Onboarding pace and how long a poll waits for project discovery.
    onboard_pacing: OnboardPacing,
    project_deadline: Duration,
}

/// An unpack-directory slot, returned to the pool on drop.
struct UnpackSlot {
    slot: usize,
    pool: Arc<parking_lot::Mutex<Vec<usize>>>,
}

impl Drop for UnpackSlot {
    fn drop(&mut self) {
        self.pool.lock().push(self.slot);
    }
}

impl AntigravityPoller {
    pub fn new(config: ConfigStore, data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        sweep_stale_probe_homes(&data_dir.join(PROBE_HOMES_DIR));
        clear_dir_contents(&data_dir.join(PROBE_UNPACK_DIR));
        Self {
            config,
            data_dir,
            http: reqwest::Client::new(),
            quota_endpoints: None,
            timeout: Duration::from_secs(30),
            probe_timeout: ANTIGRAVITY_PROBE_TIMEOUT,
            renewal: None,
            probes: Arc::new(tokio::sync::Semaphore::new(ANTIGRAVITY_PROBE_CONCURRENCY)),
            unpack_slots: Arc::new(parking_lot::Mutex::new(
                (0..ANTIGRAVITY_PROBE_CONCURRENCY).rev().collect(),
            )),
            summary_cooldown: parking_lot::Mutex::new(HashMap::new()),
            onboard_pacing: OnboardPacing::default(),
            project_deadline: POLL_PROJECT_DEADLINE,
        }
    }

    /// Override the onboarding pace (tests).
    pub fn with_onboard_pacing(mut self, pacing: OnboardPacing) -> Self {
        self.onboard_pacing = pacing;
        self
    }

    /// Override how long a poll waits for project discovery (tests).
    pub fn with_project_deadline(mut self, deadline: Duration) -> Self {
        self.project_deadline = deadline;
        self
    }

    /// The parent of this poller's probe homes.
    fn probe_homes(&self) -> PathBuf {
        self.data_dir.join(PROBE_HOMES_DIR)
    }

    /// Take a free unpack slot (one exists for every probe permit), make sure
    /// its private directory exists and empty it (a probe whose future was
    /// dropped mid-flight leaves its files behind).
    fn unpack_slot(&self) -> std::io::Result<(UnpackSlot, PathBuf)> {
        let slot = self
            .unpack_slots
            .lock()
            .pop()
            .ok_or_else(|| std::io::Error::other("no free probe unpack slot"))?;
        let slot = UnpackSlot {
            slot,
            pool: self.unpack_slots.clone(),
        };
        let root = self.data_dir.join(PROBE_UNPACK_DIR);
        create_private_tree(&self.data_dir, &root)?;
        let dir = root.join(slot.slot.to_string());
        crate::util::create_private_dir(&dir)?;
        clear_dir_contents(&dir);
        Ok((slot, dir))
    }

    /// A fresh owner-only probe home under the data directory.
    fn probe_home(&self) -> std::io::Result<tempfile::TempDir> {
        let parent = self.probe_homes();
        create_private_tree(&self.data_dir, &parent)?;
        let mut b = tempfile::Builder::new();
        b.prefix(PROBE_HOME_PREFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            b.permissions(std::fs::Permissions::from_mode(0o700));
        }
        b.tempdir_in(&parent)
    }

    /// Renew an expiring access token (vault + account home) before each ACP
    /// probe, so the server never falls back to an interactive login.
    pub fn with_token_renewal(
        mut self,
        db: Database,
        vault: Arc<Vault>,
        http: reqwest::Client,
    ) -> Self {
        self.http = http.clone();
        self.renewal = Some(Renewal { db, vault, http });
        self
    }

    /// Query only these Cloud Code base URLs for the quota summary (tests).
    /// An empty list skips the summary and goes straight to the ACP probe.
    pub fn with_quota_endpoints(mut self, endpoints: Vec<String>) -> Self {
        self.quota_endpoints = Some(endpoints);
        self
    }

    /// The Cloud Code base URLs to query, without trailing slashes.
    fn quota_endpoints(&self) -> Vec<String> {
        match &self.quota_endpoints {
            Some(e) => normalized_endpoints(e.clone()),
            None => antigravity_cloud_code_endpoints(&self.config),
        }
    }

    /// Override the ACP probe timeout (tests).
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    async fn status_command(
        &self,
        account: &AccountConfig,
        probe: &pill_router_core::config::HarnessBinary,
    ) -> Result<PollResult, PollError> {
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
        let out = crate::process::output_within(&mut cmd, self.timeout)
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

    /// Renew an expiring token first (see [`Self::with_token_renewal`]).
    /// `Err(result)`: the poll is over (the credential needs a sign-in).
    async fn effective_credential(
        &self,
        account: &AccountConfig,
        credential: &OAuthCredential,
    ) -> Result<Result<OAuthCredential, PollResult>, PollError> {
        let Some(r) = &self.renewal else {
            return Ok(Ok(credential.clone()));
        };
        // A credential the token endpoint itself rejected stays out until a
        // new credential (a sign-in) clears the marker: polling again would
        // only spend another request on a revoked grant. A `needs_signin`
        // status from weaker evidence (server stderr) is polled again.
        if r.db
            .account_meta(&account.id, crate::credentials::META_RENEWAL_REJECTED)
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(Err(PollResult::signin_required()));
        }
        match renew_expiring_antigravity_token(
            &self.config,
            &r.db,
            &r.vault,
            &r.http,
            &self.data_dir,
            &account.id,
        )
        .await
        {
            Ok(Some(c)) => Ok(Ok(c)),
            Ok(None) | Err(AcpError::NeedsSignin { .. }) => Ok(Err(PollResult::signin_required())),
            Err(e) => Err(PollError::Other(e.to_string())),
        }
    }

    /// Whether the quota summary is paused for this account and token.
    fn summary_cooling_down(&self, account_id: &str, token: &str) -> bool {
        let mut map = self.summary_cooldown.lock();
        match map.get(account_id) {
            Some((until, fp)) if Instant::now() < *until && *fp == token_fingerprint(token) => true,
            Some(_) => {
                map.remove(account_id);
                false
            }
            None => false,
        }
    }

    /// Pause the quota summary for this account while it holds `token`.
    fn start_summary_cooldown(&self, account_id: &str, token: &str) {
        self.summary_cooldown.lock().insert(
            account_id.to_string(),
            (
                Instant::now() + SUMMARY_REJECTED_COOLDOWN,
                token_fingerprint(token),
            ),
        );
    }

    /// Quota from the Cloud Code quota summary. `Err` (logged by the caller)
    /// means no usable answer: the ACP probe runs instead. A token renewed
    /// here (after a 401) replaces `credential`, so the fallback uses it.
    ///
    /// `stored` is the account's stored Cloud Code project; `seen` gets the
    /// last `loadCodeAssist` answer (reused to resolve the project).
    async fn quota_summary(
        &self,
        account: &AccountConfig,
        credential: &mut OAuthCredential,
        stored: Option<&str>,
        seen: &mut Option<CodeAssist>,
    ) -> Result<SummaryPoll, String> {
        let endpoints = self.quota_endpoints();
        if endpoints.is_empty() {
            return Err("no quota endpoint configured".into());
        }
        let mut renewed = false;
        loop {
            let token = credential.access_token.expose().to_string();
            // `loadCodeAssist` runs on every poll (plan changes, validation).
            // With the project already known both calls go out at once.
            let (assists, summary) = match stored {
                Some(p) => {
                    tokio::join!(
                        self.load_code_assist_answers(&endpoints, &token),
                        self.summary_calls(&endpoints, &token, Some(p)),
                    )
                }
                None => {
                    let assists = self.load_code_assist_answers(&endpoints, &token).await;
                    let summary = match code_assist_from(&endpoints, &assists) {
                        CodeAssist::Unauthorized => Vec::new(),
                        CodeAssist::Loaded { project, .. } => {
                            self.summary_calls(&endpoints, &token, project.as_deref())
                                .await
                        }
                        _ => self.summary_calls(&endpoints, &token, None).await,
                    };
                    (assists, summary)
                }
            };
            let assist = code_assist_from(&endpoints, &assists);
            // Each endpoint's summary is read with the plan that endpoint
            // itself named (see [`merge_endpoint_summaries`]).
            let tiers = code_assist_tiers(&assists);
            let primary = code_assist_primary(&assists);
            let mut validation = false;
            let mut unauthorized = false;
            let mut plan_tier = None;
            *seen = Some(assist.clone());
            let assist_project = match &assist {
                CodeAssist::Loaded {
                    project: Some(p), ..
                } => Some(p.clone()),
                _ => stored.map(str::to_string),
            };
            match assist {
                CodeAssist::Loaded { tier, .. } => plan_tier = tier,
                CodeAssist::ValidationRequired => validation = true,
                CodeAssist::Unauthorized => unauthorized = true,
                CodeAssist::Failed(why) => {
                    tracing::debug!(account = %account.id, %why, "antigravity loadCodeAssist failed");
                }
            }
            let mut answers = Vec::new();
            let mut failures = Vec::new();
            // Each endpoint's raw summary, for the plan details.
            let mut raw: BTreeMap<usize, Value> = BTreeMap::new();
            for (i, (endpoint, res)) in endpoints.iter().zip(summary).enumerate() {
                if let CloudCodeAnswer::Ok(v) = &res {
                    raw.insert(i, v.clone());
                }
                match res {
                    CloudCodeAnswer::Ok(v) => answers.push((
                        i,
                        EndpointSummary {
                            tier: tiers.get(i).cloned().flatten(),
                            answer: v,
                        },
                    )),
                    CloudCodeAnswer::ValidationRequired => validation = true,
                    CloudCodeAnswer::Unauthorized => unauthorized = true,
                    CloudCodeAnswer::Rejected(why) | CloudCodeAnswer::Failed(why) => {
                        failures.push(format!("{endpoint}: {why}"))
                    }
                }
            }
            if answers.is_empty() && !validation && unauthorized {
                if renewed {
                    self.start_summary_cooldown(&account.id, &token);
                    return Err("quota summary rejected the renewed token".into());
                }
                let Some(r) = &self.renewal else {
                    return Err("quota summary rejected the token".into());
                };
                renewed = true;
                match renew_rejected_antigravity_token(
                    &self.config,
                    &r.db,
                    &r.vault,
                    &r.http,
                    &self.data_dir,
                    &account.id,
                    &token,
                )
                .await
                {
                    Ok(Some(c)) if c.access_token.expose() != token => {
                        *credential = c;
                        continue;
                    }
                    Ok(Some(c)) => {
                        *credential = c;
                        self.start_summary_cooldown(&account.id, &token);
                        return Err(
                            "quota summary rejected the token and it could not be renewed".into(),
                        );
                    }
                    Ok(None) | Err(AcpError::NeedsSignin { .. }) => {
                        return Ok(SummaryPoll {
                            result: PollResult::signin_required(),
                            unmetered: false,
                        });
                    }
                    Err(e) => return Err(format!("token renewal failed: {e}")),
                }
            }
            let merged = merge_endpoint_summaries(
                plan_tier.as_deref(),
                stored_plan_stand_in(&tiers, endpoints.len(), Some(account.plan_tier.as_str())),
                primary,
                answers,
            );
            if merged.dropped > 0 {
                tracing::debug!(account = %account.id, plan = ?plan_tier, dropped = merged.dropped, "antigravity quota summaries answering for another plan were ignored");
            }
            let mut buckets = merged.buckets;
            let validation_required = validation || merged.validation_required;
            // A paid plan the answers stand for wins over a free plan the
            // primary endpoint named (its paid twin may have failed to answer).
            let plan_tier = merged.plan.or(plan_tier).or(merged.tier);
            let workspace = plan_tier.as_deref().is_some_and(is_workspace_plan_tier);
            // Plan details come from the plan's own answers: the
            // `loadCodeAssist` that named the plan, and the kept summary
            // (the primary endpoint's when it was kept).
            let assist_raw = plan_assist_answer(&assists, primary, plan_tier.as_deref());
            let summary_raw = merged
                .kept
                .iter()
                .find(|i| Some(**i) == primary)
                .or(merged.kept.first())
                .and_then(|i| raw.get(i));
            let mut details = plan_details_of(assist_raw, summary_raw);
            if workspace {
                // The raw shapes, for a Workspace plan only, redacted.
                if let Some(a) = assist_raw {
                    tracing::debug!(account = %account.id, response = %redact_dump(a), "antigravity workspace loadCodeAssist (redacted)");
                }
                for i in &merged.kept {
                    if let (Some(e), Some(v)) = (endpoints.get(*i), raw.get(i)) {
                        tracing::debug!(account = %account.id, endpoint = %e, response = %redact_dump(v), "antigravity workspace retrieveUserQuotaSummary (redacted)");
                    }
                }
            }
            if buckets.is_empty() {
                if validation_required {
                    return Ok(SummaryPoll {
                        result: PollResult {
                            validation_required,
                            plan_tier,
                            passive: true,
                            plan_details: Some(details),
                            ..Default::default()
                        },
                        unmetered: false,
                    });
                }
                return Err(if failures.is_empty() {
                    "quota summary returned no buckets".into()
                } else {
                    failures.join("; ")
                });
            }
            if !failures.is_empty() {
                tracing::debug!(account = %account.id, failures = %failures.join("; "), "an antigravity quota endpoint failed; using the others");
            }
            let mut unmetered = merged.unmetered;
            if workspace
                && !validation_required
                && self
                    .config
                    .current()
                    .pollers
                    .antigravity_workspace_user_quota
            {
                if let (Some(plan), Some(project)) = (plan_tier.as_deref(), &assist_project) {
                    // Only endpoints whose own `loadCodeAssist` named this
                    // plan: another plan's answer is never this plan's quota.
                    let confirmed: Vec<usize> = tiers
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.as_deref().is_some_and(|t| same_tier(t, plan)))
                        .map(|(i, _)| i)
                        .collect();
                    let (models, gemini) = self
                        .user_quota(account, &endpoints, &confirmed, &token, project)
                        .await;
                    details.model_quotas = models;
                    // Real metered windows for the plan's Gemini, unless the
                    // summary already metered it.
                    if !gemini.is_empty() && !has_gemini(&buckets) {
                        buckets.extend(gemini);
                        buckets.sort_by(|a, b| a.key.cmp(&b.key));
                        unmetered = false;
                    }
                }
            }
            return Ok(SummaryPoll {
                result: PollResult {
                    buckets,
                    validation_required,
                    plan_tier,
                    plan_details: Some(details),
                    ..Default::default()
                },
                unmetered,
            });
        }
    }

    /// `retrieveUserQuota` (read-only, per-model) for a Workspace plan, on the
    /// endpoints at `confirmed` at once: the models it reports and the
    /// Gemini family windows they give ([`user_quota_buckets`], merged
    /// across endpoints). A failed call gives nothing (logged at debug).
    async fn user_quota(
        &self,
        account: &AccountConfig,
        endpoints: &[String],
        confirmed: &[usize],
        token: &str,
        project: &str,
    ) -> (Vec<ModelQuota>, Vec<QuotaBucket>) {
        let body = json!({"project": project});
        let picked: Vec<&String> = confirmed.iter().filter_map(|i| endpoints.get(*i)).collect();
        let answers = futures::future::join_all(
            picked
                .iter()
                .map(|e| self.cloud_code_post(e, USER_QUOTA_PATH, token, &body)),
        )
        .await;
        let now = chrono::Utc::now();
        let mut models = Vec::new();
        let mut lists = Vec::new();
        for (endpoint, answer) in picked.into_iter().zip(answers) {
            match answer {
                CloudCodeAnswer::Ok(v) => {
                    tracing::debug!(account = %account.id, %endpoint, response = %redact_dump(&v), "antigravity workspace retrieveUserQuota (redacted)");
                    let m = user_quota_models(&v);
                    lists.push(user_quota_buckets(&m, now));
                    if models.is_empty() {
                        models = m;
                    }
                }
                other => {
                    tracing::debug!(account = %account.id, %endpoint, answer = ?other, "antigravity workspace retrieveUserQuota unavailable");
                }
            }
        }
        (models, merge_antigravity_buckets_at(lists, now))
    }

    /// `retrieveUserQuotaSummary` on every endpoint at once (answers in
    /// endpoint order).
    async fn summary_calls(
        &self,
        endpoints: &[String],
        token: &str,
        project: Option<&str>,
    ) -> Vec<CloudCodeAnswer> {
        let body = match project {
            Some(p) => json!({"project": p}),
            None => json!({}),
        };
        futures::future::join_all(
            endpoints
                .iter()
                .map(|e| self.cloud_code_post(e, QUOTA_SUMMARY_PATH, token, &body)),
        )
        .await
    }

    async fn load_code_assist(&self, endpoints: &[String], token: &str) -> CodeAssist {
        load_code_assist(&self.http, &self.config, endpoints, token).await
    }

    async fn load_code_assist_answers(
        &self,
        endpoints: &[String],
        token: &str,
    ) -> Vec<CloudCodeAnswer> {
        load_code_assist_answers(&self.http, &self.config, endpoints, token).await
    }

    async fn cloud_code_post(
        &self,
        base: &str,
        path: &str,
        token: &str,
        body: &Value,
    ) -> CloudCodeAnswer {
        cloud_code_post(&self.http, &self.config, base, path, token, body).await
    }

    /// Quota from an ACP probe of the configured Antigravity server, run
    /// with the (already renewed) `effective` credential.
    async fn acp_probe(
        &self,
        account: &AccountConfig,
        effective: &OAuthCredential,
    ) -> Result<PollResult, PollError> {
        let provider = SubscriptionProvider::Antigravity;
        let cfg = self.config.current();
        let bin = cfg.harness.binary_for(provider);
        let Some(path) = find_on_path(&bin.path, std::env::var_os("PATH").as_deref()) else {
            // No Antigravity server installed: keep harness-observed state.
            return Ok(passive());
        };
        let fresh = token_is_fresh(effective);
        let _permit = self
            .probes
            .acquire()
            .await
            .map_err(|e| PollError::Other(e.to_string()))?;
        let (_slot, unpack) = self
            .unpack_slot()
            .map_err(|e| PollError::Other(format!("cannot prepare the probe unpack dir: {e}")))?;
        let dir = self
            .probe_home()
            .map_err(|e| PollError::Other(format!("cannot create a probe home: {e}")))?;
        let settings = SigninSettings::from_config_and_env(&cfg.signin);
        prepare_probe_home(
            dir.path(),
            &account_home(&self.data_dir, provider, &account.id),
            effective,
            settings.endpoints(provider),
        )
        .map_err(|e| PollError::Other(format!("cannot prepare the probe home: {e}")))?;
        let mut args = bin.args.clone();
        if !args.iter().any(|a| a == "--debug") {
            args.push("--debug".into());
        }
        let mut cmd = provider_command(provider, &path.display().to_string(), dir.path())
            .map_err(|e| PollError::Other(e.to_string()))?;
        // HOME, GEMINI_HOME and the XDG dirs stay on the throwaway probe home
        // (the token lives there); TMPDIR is the slot's short scratch dir, so
        // its socket paths stay under the macOS limit.
        cmd.env("TMPDIR", &unpack);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child =
            crate::process::OwnedChild::new(cmd.spawn().map_err(|e| {
                PollError::Other(format!("cannot start `{}`: {e}", path.display()))
            })?);
        let outcome = tokio::time::timeout(
            self.probe_timeout,
            drive_probe(&mut child, &dir.path().display().to_string()),
        )
        .await;
        // The probe server and its helpers (`agy_acp_server`) all go.
        child.shutdown(Duration::from_millis(500)).await;
        clear_dir_contents(&unpack);
        drop(dir);
        let outcome = outcome.map_err(|_| {
            PollError::Transport(format!(
                "antigravity ACP probe timed out after {}s",
                self.probe_timeout.as_secs()
            ))
        })??;
        probe_result(&outcome, fresh)
    }
}

/// One Cloud Code call's outcome.
#[derive(Debug)]
enum CloudCodeAnswer {
    Ok(Value),
    /// HTTP 403 naming `VALIDATION_REQUIRED`.
    ValidationRequired,
    /// HTTP 401: the access token was refused.
    Unauthorized,
    /// A definitive client error (a 4xx other than 401, 408, 429 or a
    /// validation 403): asking again, or another endpoint, answers the same.
    Rejected(String),
    /// Transport error or any other status (logged, never fatal).
    Failed(String),
}

/// What `loadCodeAssist` said.
#[derive(Debug, Clone)]
enum CodeAssist {
    Loaded {
        project: Option<String>,
        tier: Option<String>,
        /// What onboarding can do for an account without a project.
        onboard: OnboardPlan,
    },
    ValidationRequired,
    Unauthorized,
    Failed(String),
}

/// Whether an account without a project may be onboarded, and into which
/// tier.
#[derive(Debug, Clone, PartialEq)]
enum OnboardPlan {
    /// A managed tier: Google creates the project itself.
    Managed(String),
    /// Onboarding cannot give this account a project (why, for the logs).
    Ineligible(String),
}

/// The tier Google sets the project up for itself.
const FREE_TIER: &str = "free-tier";

/// A project named as a string or as `{"id": ...}`.
fn project_of(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(p)) => Some(p.clone()),
        Some(o) => o.get("id").and_then(Value::as_str).map(str::to_string),
        None => None,
    }
    .map(|p| p.trim().to_string())
    .filter(|p| !p.is_empty())
}

/// The non-blank `id` of a tier object.
fn tier_id_of(t: Option<&Value>) -> Option<String> {
    t.and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Cloud Code's onboarding contract for an account `loadCodeAssist` names no
/// project for. An account that already has a plan (`currentTier`) is never
/// onboarded again: its plan needs a Google Cloud project of its own. Only a
/// managed tier is set up: the default allowed tier, else `free-tier`, and
/// only when it does not ask for a user-supplied project
/// (`userDefinedCloudaicompanionProject`). `ineligibleTiers` reasons are kept
/// for the logs.
fn onboard_plan(v: &Value) -> OnboardPlan {
    let reasons: Vec<String> = v
        .get("ineligibleTiers")
        .and_then(Value::as_array)
        .map(|ts| {
            ts.iter()
                .filter_map(|t| t.get("reasonMessage").and_then(Value::as_str))
                .map(|r| r.chars().take(200).collect())
                .collect()
        })
        .unwrap_or_default();
    let with_reasons = |why: String| {
        OnboardPlan::Ineligible(if reasons.is_empty() {
            why
        } else {
            format!("{why} ({})", reasons.join("; "))
        })
    };
    if let Some(t) = tier_id_of(v.get("currentTier")) {
        return with_reasons(format!(
            "the account is already on tier `{t}` without a project (it needs its own Google Cloud project)"
        ));
    }
    let allowed = v
        .get("allowedTiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let user_project = |t: &Value| {
        t.get("userDefinedCloudaicompanionProject")
            .and_then(Value::as_bool)
            == Some(true)
    };
    let default = allowed
        .iter()
        .find(|t| t.get("isDefault").and_then(Value::as_bool) == Some(true));
    let free = allowed
        .iter()
        .find(|&t| tier_id_of(Some(t)).as_deref() == Some(FREE_TIER));
    let managed = [default, free]
        .into_iter()
        .flatten()
        .find(|&t| !user_project(t))
        .and_then(|t| tier_id_of(Some(t)));
    match (managed, default) {
        (Some(t), _) => OnboardPlan::Managed(t),
        (None, Some(d)) => with_reasons(format!(
            "the default tier `{}` needs a Google Cloud project of the user's own",
            tier_id_of(Some(d)).unwrap_or_default()
        )),
        (None, None) => with_reasons("Cloud Code offers no tier it sets up itself".into()),
    }
}

/// A `loadCodeAssist` answer: plan (`paidTier` before `currentTier`),
/// project and what onboarding could do without one.
fn code_assist_of(v: &Value) -> CodeAssist {
    let tier = ["paidTier", "currentTier"]
        .iter()
        .find_map(|k| tier_id_of(v.get(*k)));
    if tier.is_none()
        && v.to_string()
            .to_ascii_uppercase()
            .contains(VALIDATION_REQUIRED)
    {
        return CodeAssist::ValidationRequired;
    }
    CodeAssist::Loaded {
        project: project_of(v.get("cloudaicompanionProject")),
        tier,
        onboard: onboard_plan(v),
    }
}

/// What one `onboardUser` answer (a long-running operation) says.
#[derive(Debug, PartialEq)]
enum Onboarding {
    Project(String),
    /// Finished without naming a project.
    Done,
    /// Finished with an error (message for the logs).
    Error(String),
    /// Still running: ask again.
    Pending,
}

fn onboarding_of(v: &Value) -> Onboarding {
    let response = v.get("response").unwrap_or(v);
    if let Some(p) = project_of(response.get("cloudaicompanionProject")) {
        return Onboarding::Project(p);
    }
    if v.get("done").and_then(Value::as_bool) != Some(true) {
        return Onboarding::Pending;
    }
    match v.get("error").filter(|e| !e.is_null()) {
        Some(e) => Onboarding::Error(
            e.get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| e.to_string())
                .chars()
                .take(200)
                .collect(),
        ),
        None => Onboarding::Done,
    }
}

/// How the Cloud Code project of an Antigravity account was resolved. The
/// strings are details for the logs; [`ProjectLookup::problem`] is what the
/// account shows.
#[derive(Debug, Clone, PartialEq)]
pub enum ProjectLookup {
    Found(String),
    /// Google has no project for the account and onboarding cannot make one
    /// (or it finished without one, or refused outright).
    Missing(String),
    /// Google wants the account verified first.
    ValidationRequired,
    /// The access token was refused.
    Unauthorized,
    /// Onboarding is still running (or outlasted the caller's wait; it
    /// carries on and records the project when it ends).
    Pending(String),
    /// No usable answer (network, server error, an onboarding error).
    Failed(String),
    /// `pollers.antigravity_quota_summary = false`: Cloud Code is never
    /// called, so a project that is not stored stays unknown.
    Disabled,
}

impl ProjectLookup {
    /// The plain-English problem an account without a project shows
    /// (`None` once found).
    pub fn problem(&self) -> Option<String> {
        let s = match self {
            ProjectLookup::Found(_) => return None,
            ProjectLookup::Missing(_) => crate::antigravity_project::NO_PROJECT_PROBLEM,
            ProjectLookup::ValidationRequired => {
                "Google asks to verify this account before it can be used"
            }
            ProjectLookup::Unauthorized => {
                "Google refused this account's access while checking its project; will retry"
            }
            ProjectLookup::Pending(_) => {
                "Google is still setting up this account's project; will retry"
            }
            ProjectLookup::Failed(_) => {
                "Couldn't check this account's project with Google; will retry"
            }
            ProjectLookup::Disabled => {
                "This account's project isn't known, and lookups with Google are turned off"
            }
        };
        Some(s.to_string())
    }

    /// The detail behind it, for the logs.
    pub fn detail(&self) -> &str {
        match self {
            ProjectLookup::Found(p) => p,
            ProjectLookup::Missing(d) | ProjectLookup::Pending(d) | ProjectLookup::Failed(d) => d,
            ProjectLookup::ValidationRequired => "loadCodeAssist asks for validation",
            ProjectLookup::Unauthorized => "Cloud Code refused the access token",
            ProjectLookup::Disabled => "pollers.antigravity_quota_summary = false",
        }
    }
}

/// How often `onboardUser` is asked about a running onboarding.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OnboardPacing {
    /// Most calls per onboarding (at least 1).
    pub attempts: usize,
    /// Pause between calls while it is still running.
    pub interval: Duration,
}

impl Default for OnboardPacing {
    fn default() -> Self {
        Self {
            attempts: ONBOARD_ATTEMPTS,
            interval: ONBOARD_POLL_INTERVAL,
        }
    }
}

/// Cloud Code base URLs, trimmed, without trailing slashes or blanks.
fn normalized_endpoints(list: Vec<String>) -> Vec<String> {
    list.into_iter()
        .map(|u| u.trim().trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .collect()
}

/// The Cloud Code base URLs Antigravity accounts are asked: the configured
/// `pollers.antigravity_quota_base_url`, else [`ANTIGRAVITY_QUOTA_ENDPOINTS`].
pub fn antigravity_cloud_code_endpoints(config: &ConfigStore) -> Vec<String> {
    let configured = config.current().pollers.antigravity_quota_base_url.clone();
    let list = match configured.as_deref().map(str::trim) {
        Some(u) if !u.is_empty() => vec![u.to_string()],
        _ => ANTIGRAVITY_QUOTA_ENDPOINTS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };
    normalized_endpoints(list)
}

/// Whether pill-router may call Cloud Code at all
/// (`pollers.antigravity_quota_summary`).
pub fn antigravity_cloud_code_enabled(config: &ConfigStore) -> bool {
    config.current().pollers.antigravity_quota_summary
}

/// One Cloud Code call with the Antigravity hub headers.
async fn cloud_code_post(
    http: &reqwest::Client,
    config: &ConfigStore,
    base: &str,
    path: &str,
    token: &str,
    body: &Value,
) -> CloudCodeAnswer {
    let ua = antigravity_user_agent(&config.current().pollers);
    let version = antigravity_client_version(&ua);
    let resp = match http
        .post(format!("{base}{path}"))
        .timeout(QUOTA_HTTP_TIMEOUT)
        .bearer_auth(token)
        .header(reqwest::header::USER_AGENT, ua)
        .header(reqwest::header::ACCEPT, "application/json")
        .header("x-client-name", "antigravity")
        .header("x-client-version", version)
        .json(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return CloudCodeAnswer::Failed(format!("transport: {}", e.without_url())),
    };
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    match status {
        200..=299 => match serde_json::from_str::<Value>(&text) {
            Ok(v) => CloudCodeAnswer::Ok(v),
            Err(e) => CloudCodeAnswer::Failed(format!("invalid JSON: {e}")),
        },
        401 => CloudCodeAnswer::Unauthorized,
        403 if text.to_ascii_uppercase().contains(VALIDATION_REQUIRED) => {
            CloudCodeAnswer::ValidationRequired
        }
        408 | 429 => CloudCodeAnswer::Failed(format!("HTTP {status}: {}", error_summary(&text))),
        400..=499 => CloudCodeAnswer::Rejected(format!("HTTP {status}: {}", error_summary(&text))),
        _ => CloudCodeAnswer::Failed(format!("HTTP {status}: {}", error_summary(&text))),
    }
}

/// The project and plan from `loadCodeAssist`, asked of every endpoint at
/// once: the first endpoint (in order) that answers or flags validation
/// wins; otherwise a 401 anywhere means the token was refused.
async fn load_code_assist(
    http: &reqwest::Client,
    config: &ConfigStore,
    endpoints: &[String],
    token: &str,
) -> CodeAssist {
    let answers = load_code_assist_answers(http, config, endpoints, token).await;
    code_assist_from(endpoints, &answers)
}

/// `loadCodeAssist` asked of every endpoint at once (answers in endpoint
/// order).
async fn load_code_assist_answers(
    http: &reqwest::Client,
    config: &ConfigStore,
    endpoints: &[String],
    token: &str,
) -> Vec<CloudCodeAnswer> {
    let body = json!({"metadata": {"ideType": "ANTIGRAVITY"}});
    futures::future::join_all(
        endpoints
            .iter()
            .map(|e| cloud_code_post(http, config, e, LOAD_CODE_ASSIST_PATH, token, &body)),
    )
    .await
}

/// The plan each endpoint's `loadCodeAssist` answer names (`None` where it
/// did not answer or named none), in endpoint order.
fn code_assist_tiers(answers: &[CloudCodeAnswer]) -> Vec<Option<String>> {
    answers
        .iter()
        .map(|a| match a {
            CloudCodeAnswer::Ok(v) => match code_assist_of(v) {
                CodeAssist::Loaded { tier, .. } => tier,
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Whether two plan tier ids name the same plan (case and `-`/`_` aside).
fn same_tier(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().to_ascii_lowercase().replace('-', "_");
    norm(a) == norm(b)
}

/// The `loadCodeAssist` answer the plan details are read from: the first
/// that named `plan`, else the primary one.
fn plan_assist_answer<'a>(
    answers: &'a [CloudCodeAnswer],
    primary: Option<usize>,
    plan: Option<&str>,
) -> Option<&'a Value> {
    let ok = |a: &'a CloudCodeAnswer| match a {
        CloudCodeAnswer::Ok(v) => Some(v),
        _ => None,
    };
    plan.and_then(|p| {
        answers
            .iter()
            .filter_map(ok)
            .find(|v| match code_assist_of(v) {
                CodeAssist::Loaded { tier: Some(t), .. } => same_tier(&t, p),
                _ => false,
            })
    })
    .or_else(|| primary.and_then(|i| answers.get(i)).and_then(ok))
}

/// The endpoint (index) whose `loadCodeAssist` answer [`code_assist_from`]
/// takes: the first that answers.
fn code_assist_primary(answers: &[CloudCodeAnswer]) -> Option<usize> {
    answers
        .iter()
        .position(|a| matches!(a, CloudCodeAnswer::Ok(_)))
        .filter(|i| {
            !answers[..*i]
                .iter()
                .any(|a| matches!(a, CloudCodeAnswer::ValidationRequired))
        })
}

/// The project and plan from every endpoint's `loadCodeAssist` answer: the
/// first endpoint (in order) that answers or flags validation wins;
/// otherwise a 401 anywhere means the token was refused.
fn code_assist_from(endpoints: &[String], answers: &[CloudCodeAnswer]) -> CodeAssist {
    let mut unauthorized = false;
    let mut failures = Vec::new();
    for (endpoint, answer) in endpoints.iter().zip(answers) {
        match answer {
            CloudCodeAnswer::Ok(v) => return code_assist_of(v),
            CloudCodeAnswer::ValidationRequired => return CodeAssist::ValidationRequired,
            CloudCodeAnswer::Unauthorized => unauthorized = true,
            CloudCodeAnswer::Rejected(why) | CloudCodeAnswer::Failed(why) => {
                failures.push(format!("{endpoint}: {why}"))
            }
        }
    }
    if unauthorized {
        CodeAssist::Unauthorized
    } else if failures.is_empty() {
        CodeAssist::Failed("no endpoint answered".into())
    } else {
        CodeAssist::Failed(failures.join("; "))
    }
}

/// Onboard an account without a project into the managed `tier` (Cloud
/// Code's `onboardUser` contract: a long-running operation asked again until
/// it is `done`). **This changes the Google account**: it enrols it in the
/// tier and Google creates its project. Endpoints are tried one at a time,
/// never at once; the next one only after the previous failed outright
/// before accepting the request. A definitive refusal (a 4xx) is final.
async fn onboard_user(
    http: &reqwest::Client,
    config: &ConfigStore,
    endpoints: &[String],
    token: &str,
    tier: &str,
    pacing: OnboardPacing,
) -> ProjectLookup {
    let body = json!({"tierId": tier, "metadata": {"ideType": "ANTIGRAVITY"}});
    let attempts = pacing.attempts.max(1);
    let mut failures = Vec::new();
    for endpoint in endpoints {
        let mut accepted = false;
        for attempt in 1..=attempts {
            match cloud_code_post(http, config, endpoint, ONBOARD_USER_PATH, token, &body).await {
                CloudCodeAnswer::Ok(v) => {
                    accepted = true;
                    match onboarding_of(&v) {
                        Onboarding::Project(p) => return ProjectLookup::Found(p),
                        Onboarding::Done => {
                            return ProjectLookup::Missing(format!(
                                "{endpoint}: onboardUser into `{tier}` finished without a project"
                            ));
                        }
                        Onboarding::Error(e) => {
                            return ProjectLookup::Failed(format!(
                                "{endpoint}: onboardUser into `{tier}` failed: {e}"
                            ));
                        }
                        Onboarding::Pending if attempt < attempts => {
                            tokio::time::sleep(pacing.interval).await;
                        }
                        Onboarding::Pending => {
                            return ProjectLookup::Pending(format!(
                                "{endpoint}: onboardUser into `{tier}` still running after {attempts} calls"
                            ));
                        }
                    }
                }
                CloudCodeAnswer::ValidationRequired => return ProjectLookup::ValidationRequired,
                CloudCodeAnswer::Unauthorized => return ProjectLookup::Unauthorized,
                CloudCodeAnswer::Rejected(why) => {
                    return ProjectLookup::Missing(format!(
                        "{endpoint}: onboardUser into `{tier}` refused: {why}"
                    ));
                }
                CloudCodeAnswer::Failed(why) => {
                    failures.push(format!("{endpoint}: {why}"));
                    if accepted {
                        // Running there: never start a second one elsewhere.
                        return ProjectLookup::Failed(format!(
                            "onboardUser failed: {}",
                            failures.join("; ")
                        ));
                    }
                    break;
                }
            }
        }
    }
    ProjectLookup::Failed(format!("onboardUser failed: {}", failures.join("; ")))
}

/// The project a `loadCodeAssist` answer leads to: the one it names, else
/// one onboarding sets up for a managed tier.
async fn project_from_assist(
    http: &reqwest::Client,
    config: &ConfigStore,
    endpoints: &[String],
    token: &str,
    pacing: OnboardPacing,
    assist: CodeAssist,
) -> ProjectLookup {
    match assist {
        CodeAssist::Loaded {
            project: Some(p), ..
        } => ProjectLookup::Found(p),
        CodeAssist::Loaded {
            onboard: OnboardPlan::Managed(tier),
            ..
        } => onboard_user(http, config, endpoints, token, &tier, pacing).await,
        CodeAssist::Loaded {
            onboard: OnboardPlan::Ineligible(why),
            ..
        } => ProjectLookup::Missing(why),
        CodeAssist::ValidationRequired => ProjectLookup::ValidationRequired,
        CodeAssist::Unauthorized => ProjectLookup::Unauthorized,
        CodeAssist::Failed(why) => ProjectLookup::Failed(format!("loadCodeAssist failed: {why}")),
    }
}

/// The Cloud Code project of the account holding `token`: the one
/// `loadCodeAssist` names, else, for an account on a managed tier, the one
/// `onboardUser` sets up (which changes the Google account; see
/// [`onboard_user`]). Never used for completions. With
/// `pollers.antigravity_quota_summary` off it makes no call and answers
/// [`ProjectLookup::Disabled`].
pub async fn discover_antigravity_project(
    http: &reqwest::Client,
    config: &ConfigStore,
    endpoints: &[String],
    token: &str,
    pacing: OnboardPacing,
) -> ProjectLookup {
    if !antigravity_cloud_code_enabled(config) {
        return ProjectLookup::Disabled;
    }
    if endpoints.is_empty() {
        return ProjectLookup::Failed("no Cloud Code endpoint configured".into());
    }
    let assist = load_code_assist(http, config, endpoints, token).await;
    project_from_assist(http, config, endpoints, token, pacing, assist).await
}

/// Longest wait for the one `loadCodeAssist` that re-reads the plan after a
/// poll has onboarded the account's project.
pub const POST_ONBOARD_TIER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a grant waits for project discovery.
pub const GRANT_PROJECT_DEADLINE: Duration = Duration::from_secs(20);
/// How long a poll waits for project discovery (well inside
/// [`super::ANTIGRAVITY_POLL_TIMEOUT`], so a slow onboarding never costs a
/// poll its quota buckets).
pub const POLL_PROJECT_DEADLINE: Duration = Duration::from_secs(25);

/// Resolves and persists an Antigravity account's Cloud Code project:
/// single-flight per account, honouring `pollers.antigravity_quota_summary`,
/// on its own task (a caller that stops waiting, or disconnects, never loses
/// a finished onboarding: the task persists it), with a bounded wait.
#[derive(Clone)]
pub struct ProjectDiscovery {
    http: reqwest::Client,
    config: ConfigStore,
    db: Option<Database>,
    data_dir: PathBuf,
    endpoints: Option<Vec<String>>,
    pacing: OnboardPacing,
    deadline: Duration,
}

impl ProjectDiscovery {
    /// `db` keeps the project in the account meta (and reads it back).
    pub fn new(
        http: reqwest::Client,
        config: ConfigStore,
        db: Option<Database>,
        data_dir: impl Into<PathBuf>,
        deadline: Duration,
    ) -> Self {
        Self {
            http,
            config,
            db,
            data_dir: data_dir.into(),
            endpoints: None,
            pacing: OnboardPacing::default(),
            deadline,
        }
    }

    /// Ask only these Cloud Code base URLs (tests).
    pub fn with_endpoints(mut self, endpoints: Vec<String>) -> Self {
        self.endpoints = Some(endpoints);
        self
    }

    pub fn with_pacing(mut self, pacing: OnboardPacing) -> Self {
        self.pacing = pacing;
        self
    }

    fn endpoints(&self) -> Vec<String> {
        match &self.endpoints {
            Some(e) => normalized_endpoints(e.clone()),
            None => antigravity_cloud_code_endpoints(&self.config),
        }
    }

    /// The account's project with `token`: the stored one, else one
    /// discovered (and persisted).
    pub async fn ensure(&self, account_id: &str, token: &str) -> ProjectLookup {
        self.ensure_with(account_id, token, None).await
    }

    /// [`Self::ensure`] reusing a `loadCodeAssist` answer the caller already
    /// has (no second call).
    async fn ensure_with(
        &self,
        account_id: &str,
        token: &str,
        known: Option<CodeAssist>,
    ) -> ProjectLookup {
        let home = account_home(
            &self.data_dir,
            SubscriptionProvider::Antigravity,
            account_id,
        );
        if let Some(p) =
            crate::antigravity_project::stored_project(self.db.as_ref(), &home, account_id)
        {
            return ProjectLookup::Found(p);
        }
        if !antigravity_cloud_code_enabled(&self.config) {
            return ProjectLookup::Disabled;
        }
        let endpoints = self.endpoints();
        if endpoints.is_empty() {
            return ProjectLookup::Failed("no Cloud Code endpoint configured".into());
        }
        let this = self.clone();
        let (id, token) = (account_id.to_string(), token.to_string());
        let task = tokio::spawn(async move {
            let queued = std::time::Instant::now();
            let fingerprint = token_fingerprint(&token);
            let lock = crate::antigravity_project::discovery_lock(&home);
            let mut last = lock.lock().await;
            // Another grant or poll may have found it meanwhile.
            if let Some(p) =
                crate::antigravity_project::stored_project(this.db.as_ref(), &home, &id)
            {
                return ProjectLookup::Found(p);
            }
            // The switch may have been turned off while this one waited.
            if !antigravity_cloud_code_enabled(&this.config) {
                return ProjectLookup::Disabled;
            }
            // A lookup with the same token ended without a project while
            // this one waited: its answer stands (no identical call again).
            if let Some(a) = last
                .as_ref()
                .filter(|a| a.ended > queued && a.token == fingerprint)
            {
                return a.lookup.clone();
            }
            let lookup = match known {
                Some(a) => {
                    project_from_assist(
                        &this.http,
                        &this.config,
                        &endpoints,
                        &token,
                        this.pacing,
                        a,
                    )
                    .await
                }
                None => {
                    discover_antigravity_project(
                        &this.http,
                        &this.config,
                        &endpoints,
                        &token,
                        this.pacing,
                    )
                    .await
                }
            };
            if let ProjectLookup::Found(p) = &lookup {
                *last = None;
                if let Err(e) =
                    crate::antigravity_project::persist_project(this.db.as_ref(), &home, &id, p)
                        .await
                {
                    tracing::warn!(account = %id, error = %e, "cannot persist the Antigravity Cloud Code project");
                }
            } else {
                *last = Some(crate::antigravity_project::DiscoveryAttempt {
                    ended: std::time::Instant::now(),
                    token: fingerprint,
                    lookup: lookup.clone(),
                });
            }
            lookup
        });
        match tokio::time::timeout(self.deadline, task).await {
            Ok(Ok(lookup)) => lookup,
            Ok(Err(e)) => ProjectLookup::Failed(format!("project discovery task failed: {e}")),
            Err(_) => ProjectLookup::Pending(format!(
                "project discovery still running after {}s; it carries on in the background",
                self.deadline.as_secs()
            )),
        }
    }
}

/// A non-reversible in-memory fingerprint of an access token (the cooldown
/// never keeps the token itself).
fn token_fingerprint(token: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut h);
    h.finish()
}

/// Create `dir` and every missing directory between `base` (left as is) and
/// it, each owner-only.
fn create_private_tree(base: &Path, dir: &Path) -> std::io::Result<()> {
    let rel = dir.strip_prefix(base).unwrap_or(dir);
    let mut at = base.to_path_buf();
    for part in rel.components() {
        at.push(part);
        crate::util::create_private_dir(&at)?;
    }
    Ok(())
}

/// Remove probe homes a crashed earlier run left behind (each may hold a
/// copy of a refresh token). Runs when the poller is built, before any probe
/// of this process starts; one poller serves a data directory.
fn sweep_stale_probe_homes(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for e in entries.flatten() {
        let stale = e
            .file_name()
            .to_string_lossy()
            .starts_with(PROBE_HOME_PREFIX)
            && e.file_type().is_ok_and(|t| t.is_dir());
        if stale {
            if let Err(err) = std::fs::remove_dir_all(e.path()) {
                tracing::warn!(error = %err, "could not remove a stale Antigravity probe home");
            }
        }
    }
}

/// Remove everything inside `dir`, keeping `dir` itself. Symlinks are removed,
/// never followed. Best effort: a missing `dir` is fine, other failures are
/// logged (the next clear tries again).
fn clear_dir_contents(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
        let removed = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(err) = removed {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(error = %err, "could not clear the Antigravity probe scratch dir");
            }
        }
    }
}

/// Whether `cred` is known to stay valid for a while: renewed just now, or
/// confirmed unexpired. A token without an expiry is not known to be fresh.
fn token_is_fresh(cred: &OAuthCredential) -> bool {
    cred.expires_at
        .is_some_and(|e| e > chrono::Utc::now() + chrono::Duration::seconds(60))
}

fn passive() -> PollResult {
    PollResult {
        passive: true,
        ..Default::default()
    }
}

/// Lay out a probe home: the account's settings (forced to personal OAuth)
/// and its token file, so the server refreshes with the client that issued
/// the grant. Nothing else from the account home (temp files, conversations,
/// brain) is touched.
fn prepare_probe_home(
    probe: &Path,
    account_home: &Path,
    cred: &OAuthCredential,
    oauth: Option<&crate::signin::SigninEndpoints>,
) -> std::io::Result<()> {
    crate::util::create_private_dir(&probe.join(ANTIGRAVITY_ACP_DIR))?;
    let settings = Path::new(ANTIGRAVITY_ACP_DIR).join("settings.json");
    for rel in [settings.as_path(), Path::new(ANTIGRAVITY_TOKEN_FILE)] {
        if let Ok(bytes) = std::fs::read(account_home.join(rel)) {
            crate::util::write_private_file(&probe.join(rel), &bytes)?;
        }
    }
    write_antigravity_settings(probe)?;
    materialize_credential_with(SubscriptionProvider::Antigravity, probe, cred, oauth)?;
    Ok(())
}

/// What a probe saw before it was stopped.
#[derive(Debug, Default)]
struct ProbeOutcome {
    stderr: String,
    /// The server asked for an interactive login.
    signin: bool,
    /// `session/new` (or `initialize`) answered with this error message.
    rpc_error: Option<String>,
}

fn has_quota_json(stderr: &str) -> bool {
    extract_models_json(stderr).is_some()
}

fn signin_marker(stderr: &str) -> bool {
    SIGNIN_MARKERS.iter().any(|m| stderr.contains(m))
}

/// Send `initialize`, then `session/new`, reading stderr alongside so the
/// pipe never fills. Returns once `session/new` answered (plus a short stderr
/// grace), the server exited, or it asked for a browser login.
async fn drive_probe(
    child: &mut tokio::process::Child,
    cwd: &str,
) -> Result<ProbeOutcome, PollError> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| PollError::Other("no stdin".into()))?;
    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .ok_or_else(|| PollError::Other("no stdout".into()))?,
    );
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| PollError::Other("no stderr".into()))?;
    write_line(
        &mut stdin,
        &rpc(
            1,
            methods::INITIALIZE,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                }
            }),
        ),
    )
    .await?;

    let mut out = ProbeOutcome::default();
    let mut err_bytes: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut line = Vec::new();
    let mut stage = 1i64;
    let mut stderr_open = true;
    let mut stdout_open = true;
    let mut grace: Option<tokio::time::Instant> = None;
    let mut scanned = 0usize;
    // Quota JSON is only looked for once a models marker was seen, and only
    // again after new stderr arrived (never a full re-parse per wake-up).
    let mut models_seen = false;
    let mut quota_checked = 0usize;
    loop {
        // Only the newly read stderr (plus a marker-sized overlap) is scanned.
        let from = scanned.saturating_sub(64);
        scanned = err_bytes.len();
        if from < scanned {
            let fresh = String::from_utf8_lossy(&err_bytes[from..]);
            if signin_marker(&fresh) {
                out.signin = true;
                break;
            }
            models_seen |= fresh.contains(MODELS_MARKER_STEM);
        }
        if let Some(deadline) = grace {
            let complete = models_seen && quota_checked != err_bytes.len() && {
                quota_checked = err_bytes.len();
                has_quota_json(&String::from_utf8_lossy(&err_bytes))
            };
            if !stderr_open || complete || tokio::time::Instant::now() >= deadline {
                break;
            }
        }
        if !stdout_open && !stderr_open {
            break;
        }
        tokio::select! {
            r = read_capped_line(&mut stdout, &mut line, MAX_HARNESS_LINE), if stdout_open && grace.is_none() => {
                match r {
                    Ok(Some(true)) => {
                        let Ok(msg) = serde_json::from_slice::<Value>(&line) else { continue };
                        let id = msg.get("id").and_then(Value::as_i64);
                        if msg.get("method").is_some() {
                            // An agent -> client request: refuse it, nothing is served here.
                            if let Some(rid) = msg.get("id").cloned() {
                                let reply = json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not supported"}});
                                let _ = write_line(&mut stdin, &reply.to_string()).await;
                            }
                            continue;
                        }
                        if id != Some(stage) {
                            continue;
                        }
                        if let Some(e) = msg.get("error") {
                            out.rpc_error = Some(
                                e.get("message").and_then(Value::as_str).map(str::to_string)
                                    .unwrap_or_else(|| e.to_string()),
                            );
                            grace = Some(tokio::time::Instant::now() + STDERR_GRACE);
                            continue;
                        }
                        if stage == 1 {
                            stage = 2;
                            write_line(
                                &mut stdin,
                                &rpc(2, methods::SESSION_NEW, json!({"cwd": cwd, "mcpServers": []})),
                            )
                            .await?;
                        } else {
                            grace = Some(tokio::time::Instant::now() + STDERR_GRACE);
                        }
                    }
                    Ok(Some(false)) => {}
                    Ok(None) | Err(_) => {
                        stdout_open = false;
                        // Exited before answering: whatever stderr holds is all there is.
                        grace = Some(tokio::time::Instant::now() + STDERR_GRACE);
                    }
                }
            }
            r = stderr.read(&mut chunk), if stderr_open => {
                match r {
                    Ok(0) | Err(_) => stderr_open = false,
                    Ok(n) => {
                        let room = MAX_PROBE_STDERR.saturating_sub(err_bytes.len());
                        err_bytes.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            _ = sleep_until(grace) => {}
        }
    }
    if stage < 2 && out.rpc_error.is_none() && !out.signin && !stdout_open {
        out.rpc_error = Some("the server exited before answering".into());
    }
    out.stderr = String::from_utf8_lossy(&err_bytes).into_owned();
    Ok(out)
}

fn rpc(id: i64, method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

async fn write_line(stdin: &mut tokio::process::ChildStdin, line: &str) -> Result<(), PollError> {
    let io = async {
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    };
    io.await
        .map_err(|e| PollError::Other(format!("antigravity probe stdin: {e}")))
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Turn what a probe saw into a poll result. `token_fresh`: the probe ran
/// with a token pill-router just renewed or confirmed unexpired, so weak
/// sign-in evidence is treated as a transient failure (retried next poll)
/// instead of locking the account out.
fn probe_result(o: &ProbeOutcome, token_fresh: bool) -> Result<PollResult, PollError> {
    if o.signin || signin_marker(&o.stderr) {
        return Ok(PollResult::signin_required());
    }
    let tier = extract_plan_tier(&o.stderr);
    if let Some(v) = extract_models_json(&o.stderr) {
        let mut r = parse_antigravity_quota(&v);
        if !r.buckets.is_empty() || r.validation_required {
            if tier.is_some() {
                r.plan_tier = tier;
            }
            return Ok(r);
        }
    }
    let blocked = o.stderr.to_ascii_uppercase().contains(VALIDATION_REQUIRED)
        || o.rpc_error
            .as_deref()
            .is_some_and(|e| e.to_ascii_uppercase().contains(VALIDATION_REQUIRED));
    let weak = WEAK_SIGNIN_MARKERS.iter().any(|m| o.stderr.contains(m));
    let rpc_signin = o.rpc_error.as_deref().is_some_and(signin_text);
    if weak || rpc_signin {
        if token_fresh {
            tracing::warn!(
                refresh_error = weak,
                rpc_error = rpc_signin,
                "antigravity probe failed to authenticate with a fresh token; retrying next poll"
            );
            return Err(PollError::Other(
                "antigravity probe could not authenticate with a fresh token (likely transient); \
                 retrying next poll"
                    .into(),
            ));
        }
        tracing::debug!("antigravity probe needs a sign-in");
        return Ok(PollResult::signin_required());
    }
    // No quota in the logs (an older server, or no `--debug` output): keep
    // harness-observed buckets and only refresh the flags and the plan.
    Ok(PollResult {
        passive: true,
        validation_required: blocked,
        plan_tier: tier,
        ..Default::default()
    })
}

/// The JSON object logged after a `CCPA fetchAvailableModels ... raw response:`
/// marker (the last complete one, when the server fetched more than once).
/// Only whitespace may separate a marker from its `{`: a marker followed by
/// anything else (an interleaved log line, possibly with its own braces) is
/// skipped, and a later marker is tried instead.
fn extract_models_json(stderr: &str) -> Option<Value> {
    let mut best: Option<(usize, Value)> = None;
    for marker in MODELS_MARKERS {
        for (i, _) in stderr.match_indices(marker) {
            let at = i + marker.len();
            let after = &stderr[at..];
            let body = after.trim_start();
            if !body.starts_with('{') {
                continue;
            }
            let start = at + (after.len() - body.len());
            let mut it = serde_json::Deserializer::from_str(&stderr[start..]).into_iter::<Value>();
            if let Some(Ok(v)) = it.next() {
                if v.is_object() && best.as_ref().is_none_or(|(b, _)| start > *b) {
                    best = Some((start, v));
                }
            }
        }
    }
    best.map(|(_, v)| v)
}

/// Plan tier from the `loadCodeAssist response:` line (a Python dict repr):
/// `paidTier.id` when present, else `currentTier.id`.
fn extract_plan_tier(stderr: &str) -> Option<String> {
    let at = stderr.rfind(CODE_ASSIST_MARKER)? + CODE_ASSIST_MARKER.len();
    let line = stderr[at..].lines().next().unwrap_or("").trim_start();
    let top = dict_entries(line)?;
    ["paidTier", "currentTier"]
        .iter()
        .find_map(|k| tier_id(&top, k))
}

/// The top-level `id` string of the tier object stored under `key` (`None`
/// when the value is not an object, e.g. Python's `None`).
fn tier_id(top: &[(String, &str)], key: &str) -> Option<String> {
    let (_, value) = top.iter().find(|(k, _)| k == key)?;
    dict_entries(value)?
        .iter()
        .find(|(k, _)| k == "id")
        .and_then(|(_, v)| quoted(v))
        .map(|(id, _)| id.trim().to_string())
        .filter(|id| !id.is_empty())
}

/// A `'...'` or `"..."` string at the start of `s` (backslash escapes
/// honoured): its content and the bytes it spans, quotes included.
fn quoted(s: &str) -> Option<(String, usize)> {
    let q = s.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let mut out = String::new();
    let mut escaped = false;
    for (i, c) in s.char_indices().skip(1) {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == q {
            return Some((out, i + 1));
        } else {
            out.push(c);
        }
    }
    None
}

/// Byte length of the value at the start of `s` (a Python dict repr or JSON
/// value): up to the `,` or closing bracket that ends it at nesting depth 0,
/// with brackets and quoted strings (which may hold either) tracked.
fn value_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                i += quoted(&s[i..])?.1;
                continue;
            }
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            b',' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    (depth == 0).then_some(b.len())
}

/// The top-level `key: value` pairs of the `{...}` object at the start of
/// `s` (values as raw text). Nested objects, lists and strings containing
/// braces or quotes are skipped as a whole, so only keys of this object are
/// returned.
fn dict_entries(s: &str) -> Option<Vec<(String, &str)>> {
    let mut rest = s.strip_prefix('{')?;
    let mut out = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.starts_with('}') {
            return Some(out);
        }
        let (key, n) = quoted(rest)?;
        rest = rest[n..].trim_start().strip_prefix(':')?.trim_start();
        let end = value_end(rest)?;
        out.push((key, rest[..end].trim_end()));
        rest = rest[end..].trim_start();
        match rest.strip_prefix(',') {
            Some(r) => rest = r,
            None if rest.starts_with('}') => return Some(out),
            None => return None,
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
        let Some(credential) = credential else {
            return Ok(PollResult::signin_required());
        };
        let status = self
            .config
            .current()
            .pollers
            .antigravity_status_command
            .clone();
        if let Some(probe) = status {
            // The status command is the only quota source, but the account
            // still needs a project to be healthy.
            let r = self.status_command(account, &probe).await?;
            let stored = self.stored_project(account);
            // Discovery calls Cloud Code with the token: renew an expiring
            // one first, as the other modes do. Not for an account the
            // status command already flagged (no discovery runs for it).
            let discovers = stored.is_none()
                && !r.needs_signin
                && !r.validation_required
                && antigravity_cloud_code_enabled(&self.config);
            let effective = if discovers {
                match self.effective_credential(account, credential).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(done)) => return Ok(done),
                    Err(e) => {
                        tracing::warn!(account = %account.id, error = %e, "antigravity token renewal failed; looking up the project with the stored token");
                        credential.clone()
                    }
                }
            } else {
                credential.clone()
            };
            return Ok(self
                .resolve_project(account, &effective, stored, None, r)
                .await);
        }
        let mut effective = match self.effective_credential(account, credential).await? {
            Ok(c) => c,
            Err(done) => return Ok(done),
        };
        let stored = self.stored_project(account);
        let mut seen = None;
        let r = if !antigravity_cloud_code_enabled(&self.config) {
            self.acp_probe(account, &effective).await?
        } else {
            let mut summary = None;
            if self.summary_cooling_down(&account.id, effective.access_token.expose()) {
                tracing::debug!(account = %account.id, "antigravity quota summary paused after it refused a renewed token; using the ACP probe");
            } else {
                match self
                    .quota_summary(account, &mut effective, stored.as_deref(), &mut seen)
                    .await
                {
                    // An unmetered Gemini group is Google's own answer:
                    // nothing to fill from a probe.
                    Ok(SummaryPoll {
                        result,
                        unmetered: true,
                    }) => summary = Some(result),
                    Ok(SummaryPoll { result, .. }) => {
                        summary = Some(self.fill_missing_gemini(account, &effective, result).await)
                    }
                    Err(why) => {
                        tracing::warn!(account = %account.id, %why, "antigravity quota summary unavailable; falling back to the ACP probe");
                    }
                }
            }
            match summary {
                Some(r) => r,
                None => {
                    let r = self.acp_probe(account, &effective).await?;
                    self.keep_summary_layout(account, r)
                }
            }
        };
        Ok(self
            .resolve_project(account, &effective, stored, seen, r)
            .await)
    }
}

impl AntigravityPoller {
    /// The account's stored Cloud Code project (token file, else account meta).
    fn stored_project(&self, account: &AccountConfig) -> Option<String> {
        let home = account_home(
            &self.data_dir,
            SubscriptionProvider::Antigravity,
            &account.id,
        );
        crate::antigravity_project::stored_project(
            self.renewal.as_ref().map(|r| &r.db),
            &home,
            &account.id,
        )
    }

    /// Make sure the account has a Cloud Code project and record it on `r`.
    /// The project the poll's `loadCodeAssist` named (`seen`) wins over the
    /// stored one and is persisted when it differs. Without either, and only
    /// while Cloud Code calls are allowed, it is discovered with the poll's
    /// token through [`ProjectDiscovery`] (single-flight, persisted, waited
    /// on for at most the poll's project deadline), reusing `seen` instead of
    /// asking `loadCodeAssist` again. An account still without one is never
    /// reported healthy: `needs_signin` when Google has none for it, else
    /// `error` with a plain reason until a later poll resolves it. Accounts
    /// already flagged (sign-in, validation) and pollers without Cloud Code
    /// endpoints (tests) are left as they are.
    async fn resolve_project(
        &self,
        account: &AccountConfig,
        credential: &OAuthCredential,
        stored: Option<String>,
        seen: Option<CodeAssist>,
        mut r: PollResult,
    ) -> PollResult {
        let named = match &seen {
            Some(CodeAssist::Loaded {
                project: Some(p), ..
            }) => Some(p.clone()),
            _ => None,
        };
        if r.needs_signin || r.validation_required {
            r.project_id = named.or(stored);
            return r;
        }
        // This poll's `loadCodeAssist` answered without a project and none
        // was stored: a project found below was onboarded by this poll.
        let onboarding =
            stored.is_none() && matches!(&seen, Some(CodeAssist::Loaded { project: None, .. }));
        let lookup = match (named, stored) {
            (Some(p), _) | (None, Some(p)) => ProjectLookup::Found(p),
            (None, None) if !antigravity_cloud_code_enabled(&self.config) => {
                ProjectLookup::Disabled
            }
            (None, None) => {
                if self.quota_endpoints().is_empty() {
                    return r;
                }
                self.project_discovery()
                    .ensure_with(&account.id, credential.access_token.expose(), seen)
                    .await
            }
        };
        match &lookup {
            ProjectLookup::Found(p) => {
                // Idempotent: writes only what differs (a project known only
                // to the account meta reaches the token file here too).
                let home = account_home(
                    &self.data_dir,
                    SubscriptionProvider::Antigravity,
                    &account.id,
                );
                let db = self.renewal.as_ref().map(|r| &r.db);
                if let Err(e) =
                    crate::antigravity_project::persist_project(db, &home, &account.id, p).await
                {
                    tracing::warn!(account = %account.id, error = %e, "cannot persist the Antigravity Cloud Code project");
                }
                r.project_id = Some(p.clone());
                if onboarding {
                    self.refresh_tier_after_onboarding(account, credential, &mut r)
                        .await;
                }
                return r;
            }
            ProjectLookup::Missing(_) => r.needs_signin = true,
            ProjectLookup::ValidationRequired => r.validation_required = true,
            _ => {}
        }
        tracing::warn!(account = %account.id, detail = %lookup.detail(), "antigravity account has no Cloud Code project");
        r.problem = lookup.problem();
        r
    }

    /// A project this poll just onboarded can change the plan
    /// Google reports: the `loadCodeAssist` before it may have said
    /// `free-tier` (or nothing) for an account whose paid or Workspace plan
    /// only shows once it has a project. When the poll read no plan or a
    /// free one, `loadCodeAssist` is asked once more (bounded by
    /// [`POST_ONBOARD_TIER_TIMEOUT`], only while Cloud Code calls are
    /// allowed) and a plan it names replaces the poll's.
    async fn refresh_tier_after_onboarding(
        &self,
        account: &AccountConfig,
        credential: &OAuthCredential,
        r: &mut PollResult,
    ) {
        if !crate::account_identity::is_unpaid_plan(r.plan_tier.as_deref())
            || !antigravity_cloud_code_enabled(&self.config)
        {
            return;
        }
        let endpoints = self.quota_endpoints();
        if endpoints.is_empty() {
            return;
        }
        let token = credential.access_token.expose();
        match tokio::time::timeout(
            POST_ONBOARD_TIER_TIMEOUT,
            self.load_code_assist(&endpoints, token),
        )
        .await
        {
            Ok(CodeAssist::Loaded {
                tier: Some(tier), ..
            }) => r.plan_tier = Some(tier),
            Ok(_) => {}
            Err(_) => {
                tracing::debug!(account = %account.id, "antigravity plan refresh after onboarding timed out");
            }
        }
    }

    /// Project discovery with this poller's client, endpoints and pace.
    fn project_discovery(&self) -> ProjectDiscovery {
        let d = ProjectDiscovery::new(
            self.http.clone(),
            self.config.clone(),
            self.renewal.as_ref().map(|r| r.db.clone()),
            self.data_dir.clone(),
            self.project_deadline,
        )
        .with_pacing(self.onboard_pacing);
        match &self.quota_endpoints {
            Some(e) => d.with_endpoints(e.clone()),
            None => d,
        }
    }
}

impl AntigravityPoller {
    /// A summary without any Gemini bucket (Google hides the "Gemini Models"
    /// group from hub versions it considers too old): the missing families
    /// come from an ACP probe run with `effective`.
    async fn fill_missing_gemini(
        &self,
        account: &AccountConfig,
        effective: &OAuthCredential,
        mut r: PollResult,
    ) -> PollResult {
        if r.passive || r.needs_signin || r.buckets.is_empty() || has_gemini(&r.buckets) {
            return r;
        }
        tracing::warn!(
            account = %account.id,
            "antigravity quota summary omitted the Gemini buckets (Google hides them from older hub versions; \
             pollers.antigravity_user_agent may need a newer antigravity/hub/<version>); \
             filling the missing families from the ACP probe"
        );
        match self.acp_probe(account, effective).await {
            Ok(p) if !p.needs_signin => {
                r.buckets = fill_missing_families(
                    std::mem::take(&mut r.buckets),
                    p.buckets,
                    chrono::Utc::now(),
                );
                // The probe's model list feeds the catalog too.
                if r.models.is_none() {
                    r.models = p.models;
                }
            }
            Ok(_) => {}
            Err(e) => {
                tracing::debug!(account = %account.id, error = %e, "antigravity ACP probe for the missing Gemini buckets failed");
            }
        }
        r
    }

    /// An ACP probe result in place of the quota summary keeps the account's
    /// stored weekly windows and Gemini family layout (see
    /// [`preserve_summary_layout`]).
    fn keep_summary_layout(&self, account: &AccountConfig, mut r: PollResult) -> PollResult {
        let Some(renewal) = &self.renewal else {
            return r;
        };
        if r.passive || r.needs_signin {
            return r;
        }
        match renewal.db.load_buckets(&account.id) {
            Ok(prior) => {
                r.buckets = preserve_summary_layout(
                    &prior,
                    std::mem::take(&mut r.buckets),
                    chrono::Utc::now(),
                );
            }
            Err(e) => {
                tracing::debug!(account = %account.id, error = %e, "cannot read stored antigravity buckets");
            }
        }
        r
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

    /// A live-shaped `retrieveUserQuotaSummary` answer: the Gemini weekly
    /// limit is spent, so Google disables its 5h bucket (fraction 1).
    fn weekly_spent_summary() -> Value {
        json!({"groups": [
            {
                "displayName": "Gemini Models",
                "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen",
                "buckets": [
                    {"bucketId": "gemini-weekly", "displayName": "Weekly Limit Remaining",
                     "window": "weekly", "resetTime": "2030-12-08T07:11:18Z", "remainingFraction": 0},
                    {"bucketId": "gemini-5h", "displayName": "Five Hour Limit Remaining",
                     "window": "5h", "resetTime": "2030-12-05T19:56:20Z", "disabled": true,
                     "remainingFraction": 1}
                ]
            },
            {
                "displayName": "Claude and GPT models",
                "buckets": [
                    {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1},
                    {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.75,
                     "resetTime": "2030-12-05T18:00:00Z"}
                ]
            }
        ]})
    }

    fn time(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s).unwrap().into()
    }

    #[test]
    fn quota_summary_groups_give_weekly_and_five_hour_buckets() {
        let r = parse_antigravity_quota(&weekly_spent_summary());
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec![
                "family_five_hour:claude_gpt",
                "family_five_hour:gemini",
                "family_seven_day:claude_gpt",
                "family_seven_day:gemini",
            ]
        );
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        let week = get("family_seven_day:gemini");
        assert_eq!(week.used_pct, 100.0);
        assert_eq!(week.resets_at, Some(time("2030-12-08T07:11:18Z")));
        // The disabled 5h bucket is exhausted until the weekly reset, not its own.
        let five = get("family_five_hour:gemini");
        assert_eq!(five.used_pct, 100.0);
        assert_eq!(five.resets_at, Some(time("2030-12-08T07:11:18Z")));
        assert_eq!(get("family_seven_day:claude_gpt").used_pct, 0.0);
        assert_eq!(get("family_five_hour:claude_gpt").used_pct, 25.0);
        assert!(r.buckets.iter().all(|b| b.eligible));
        assert!(!r.validation_required);
    }

    #[test]
    fn disabled_weekly_bucket_is_skipped() {
        let r = parse_antigravity_quota(&json!({"buckets": [
            {"bucketId": "gemini-weekly", "window": "weekly", "disabled": true, "remainingFraction": 0},
            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.5}
        ]}));
        assert_eq!(r.buckets.len(), 1);
        assert_eq!(r.buckets[0].key.to_string(), "family_five_hour:gemini");
        assert_eq!(r.buckets[0].used_pct, 50.0);
    }

    #[test]
    fn summary_families_windows_and_shapes() {
        // Top-level buckets; argon before gemini; window from the id or name;
        // a zero fraction left out of the JSON (with a reset) is exhausted.
        let r = parse_antigravity_quota(&json!({"buckets": [
            {"bucketId": "gemini-argon-weekly", "remainingFraction": 0.5},
            {"bucketId": "gemini_5h", "remainingFraction": 0.9},
            {"bucketId": "claude-gpt", "displayName": "Five Hour Limit Remaining",
             "resetTime": "2030-01-01T00:00:00Z"},
            {"bucketId": "Imagen Pro-7d", "remainingFraction": 1},
            {"bucketId": "mystery", "remainingFraction": 1},
            {"window": "weekly", "remainingFraction": 1}
        ]}));
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k);
        assert_eq!(get("family_seven_day:gemini_argon").unwrap().used_pct, 50.0);
        assert!((get("family_five_hour:gemini").unwrap().used_pct - 10.0).abs() < 1e-9);
        assert_eq!(get("family_five_hour:claude_gpt").unwrap().used_pct, 100.0);
        assert!(
            get("family_seven_day:imagen_pro").is_some(),
            "{:?}",
            r.buckets
        );
        assert_eq!(r.buckets.len(), 4, "no window or no family: skipped");

        // The group name decides when the id names no known family.
        let r = parse_antigravity_quota(&json!({"groups": [
            {"displayName": "Claude and GPT models", "buckets": [{"bucketId": "b1-weekly", "remainingFraction": 1}]},
            {"displayName": "Gemini Models", "description": "Gemini 4 Argon", "buckets": [{"window": "5h", "remainingFraction": 1}]}
        ]}));
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec!["family_five_hour:gemini", "family_seven_day:claude_gpt"]
        );

        // A bare array of groups or of buckets.
        let groups = Value::Array(weekly_spent_summary()["groups"].as_array().unwrap().clone());
        assert_eq!(parse_antigravity_quota(&groups).buckets.len(), 4);
        let bare = json!([{"bucketId": "3p-weekly", "remainingFraction": 0.2}]);
        assert_eq!(parse_antigravity_quota(&bare).buckets[0].used_pct, 80.0);
    }

    #[test]
    fn summary_validation_required_blocks_the_family() {
        let r = parse_antigravity_quota(&json!({"groups": [
            {"displayName": "Gemini Models", "status": "VALIDATION_REQUIRED",
             "buckets": [{"bucketId": "gemini-weekly", "remainingFraction": 1}]},
            {"displayName": "Claude and GPT models",
             "buckets": [{"bucketId": "3p-weekly", "remainingFraction": 1}]}
        ]}));
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert!(!get("family_seven_day:gemini").eligible);
        assert!(get("family_seven_day:claude_gpt").eligible);
    }

    #[test]
    fn summary_and_models_payloads_still_mix() {
        // Old shapes keep working next to a summary; the first shape wins a key.
        let mut v = weekly_spent_summary();
        v["models"] = json!({"gemini-4-flash": {"quotaInfo": {"remainingFraction": 0.9}}});
        let r = parse_antigravity_quota(&v);
        let five = r
            .buckets
            .iter()
            .find(|b| b.key.to_string() == "family_five_hour:gemini")
            .unwrap();
        assert_eq!(five.used_pct, 100.0);
    }

    #[test]
    fn merging_endpoints_keeps_the_most_used_window() {
        let b = |k: &str, used: f64, reset: Option<&str>| {
            QuotaBucket::new(k.parse().unwrap(), used, reset.map(time))
        };
        let mut blocked = b("family_five_hour:gemini", 10.0, None);
        blocked.eligible = false;
        blocked.ineligible_reason = Some(VALIDATION_REQUIRED.into());
        let a = vec![
            b(
                "family_seven_day:gemini",
                40.0,
                Some("2030-01-02T00:00:00Z"),
            ),
            b(
                "family_seven_day:claude_gpt",
                0.0,
                Some("2030-01-01T00:00:00Z"),
            ),
            blocked,
        ];
        let c = vec![
            b(
                "family_seven_day:gemini",
                60.0,
                Some("2030-01-03T00:00:00Z"),
            ),
            b(
                "family_seven_day:claude_gpt",
                0.0,
                Some("2030-01-05T00:00:00Z"),
            ),
            b("family_five_hour:gemini", 30.0, None),
            b("family_five_hour:claude_gpt", 5.0, None),
        ];
        for m in [
            merge_antigravity_buckets([a.clone(), c.clone()]),
            merge_antigravity_buckets([c, a]),
        ] {
            let keys: Vec<String> = m.iter().map(|b| b.key.to_string()).collect();
            assert_eq!(
                keys,
                vec![
                    "family_five_hour:claude_gpt",
                    "family_five_hour:gemini",
                    "family_seven_day:claude_gpt",
                    "family_seven_day:gemini",
                ]
            );
            let get = |k: &str| m.iter().find(|b| b.key.to_string() == k).unwrap();
            let g = get("family_seven_day:gemini");
            assert_eq!(g.used_pct, 60.0);
            assert_eq!(g.resets_at, Some(time("2030-01-03T00:00:00Z")));
            // Equal use: the later reset, whichever list came first.
            assert_eq!(
                get("family_seven_day:claude_gpt").resets_at,
                Some(time("2030-01-05T00:00:00Z"))
            );
            let five = get("family_five_hour:gemini");
            assert_eq!(five.used_pct, 30.0);
            assert!(!five.eligible, "ineligible anywhere stays ineligible");
            assert_eq!(five.ineligible_reason.as_deref(), Some(VALIDATION_REQUIRED));
        }
    }

    fn bucket(k: &str, used: f64, reset: Option<&str>) -> QuotaBucket {
        QuotaBucket::new(k.parse().unwrap(), used, reset.map(time))
    }

    #[test]
    fn disabled_five_hour_with_a_spent_weekly_blocks_until_the_weekly_reset() {
        let r = parse_antigravity_quota(&json!({"buckets": [
            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0,
             "resetTime": "2030-12-08T07:11:18Z"},
            {"bucketId": "gemini-5h", "window": "5h", "disabled": true, "remainingFraction": 1,
             "resetTime": "2030-12-05T19:56:20Z"}
        ]}));
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        let five = get("family_five_hour:gemini");
        assert_eq!(five.used_pct, 100.0);
        assert_eq!(five.resets_at, Some(time("2030-12-08T07:11:18Z")));
        assert_eq!(get("family_seven_day:gemini").used_pct, 100.0);

        // No weekly window reported: the disabled 5h window still blocks.
        let r = parse_antigravity_quota(&json!({"buckets": [
            {"bucketId": "gemini-5h", "window": "5h", "disabled": true, "remainingFraction": 1,
             "resetTime": "2030-12-05T19:56:20Z"}
        ]}));
        assert_eq!(r.buckets.len(), 1);
        assert_eq!(r.buckets[0].used_pct, 100.0);
        assert_eq!(r.buckets[0].resets_at, Some(time("2030-12-05T19:56:20Z")));
    }

    #[test]
    fn disabled_five_hour_with_weekly_room_is_skipped() {
        let r = parse_antigravity_quota(&json!({"groups": [{
            "displayName": "Gemini Models",
            "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.6,
                 "resetTime": "2030-12-08T07:11:18Z"},
                {"bucketId": "gemini-5h", "window": "5h", "disabled": true, "remainingFraction": 1,
                 "resetTime": "2030-12-05T19:56:20Z"}
            ]
        }]}));
        let keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["family_seven_day:gemini"]);
        assert!((r.buckets[0].used_pct - 40.0).abs() < 1e-9);
        assert_eq!(r.buckets[0].resets_at, Some(time("2030-12-08T07:11:18Z")));
    }

    #[test]
    fn near_exhausted_windows_snap_to_spent() {
        let used = |w: Value| used_of(&w).unwrap();
        assert_eq!(used(json!({"remainingFraction": 0.006})), 100.0);
        assert!((used(json!({"remainingFraction": 0.6})) - 40.0).abs() < 1e-9);
        assert!((used(json!({"used_percent": 98.9})) - 98.9).abs() < 1e-9);
        assert_eq!(used(json!({"used_percent": 99.0})), 100.0);
        assert_eq!(used(json!({"remaining_fraction": 0.01})), 100.0);
        assert!((used(json!({"remainingFraction": 0.011})) - 98.9).abs() < 1e-9);
        assert_eq!(used(json!({"utilization": 150})), 100.0);
        assert_eq!(used(json!({"remainingFraction": 1.5})), 0.0);
        assert_eq!(used_of(&json!({})), None);
        for bad in ["NaN", "inf", "-inf"] {
            assert_eq!(used_of(&json!({"used_percent": bad})), None, "{bad}");
            assert_eq!(used_of(&json!({"remainingFraction": bad})), None, "{bad}");
        }
    }

    #[test]
    fn near_exhausted_windows_snap_in_every_payload_shape() {
        let reset = "2030-12-08T07:11:18Z";
        let shapes = [
            json!({"buckets": [
                {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.006,
                 "resetTime": reset}
            ]}),
            json!({"families": {"gemini": {"five_hour": {"remaining_fraction": 0.006,
                                                         "resets_at": reset}}}}),
            json!({"quotas": [{"family": "gemini", "window": "5h", "remainingFraction": 0.006,
                               "reset_time": reset}]}),
            json!({"models": {"gemini-4-carbon": {"family": "gemini",
                "quotaInfo": {"remainingFraction": 0.006, "resetTime": reset}}}}),
        ];
        for v in shapes {
            let r = parse_antigravity_quota(&v);
            let b = r
                .buckets
                .iter()
                .find(|b| b.key.to_string() == "family_five_hour:gemini")
                .unwrap_or_else(|| panic!("no gemini 5h bucket in {v}"));
            assert_eq!(b.used_pct, 100.0, "{v}");
            assert!(b.exhausted_at(time("2030-12-05T00:00:00Z")), "{v}");
        }
    }

    #[test]
    fn disabled_five_hour_with_a_near_exhausted_weekly_blocks_until_the_weekly_reset() {
        let r = parse_antigravity_quota(&json!({"groups": [{
            "displayName": "Gemini Models",
            "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.006,
                 "resetTime": "2030-12-08T07:11:18Z"},
                {"bucketId": "gemini-5h", "window": "5h", "disabled": true, "remainingFraction": 1,
                 "resetTime": "2030-12-05T19:56:20Z"}
            ]
        }]}));
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        let week = get("family_seven_day:gemini");
        assert_eq!(week.used_pct, 100.0);
        let five = get("family_five_hour:gemini");
        assert_eq!(five.used_pct, 100.0);
        assert_eq!(five.resets_at, Some(time("2030-12-08T07:11:18Z")));
        assert!(five.exhausted_at(time("2030-12-06T00:00:00Z")));
    }

    #[test]
    fn merging_prefers_a_live_bucket_over_an_expired_one() {
        let now = time("2030-06-01T00:00:00Z");
        // A lagging endpoint still reports the window spent with a reset that
        // has passed; the other one already shows the post-reset window.
        let stale = vec![bucket(
            "family_seven_day:gemini",
            100.0,
            Some("2030-05-31T23:00:00Z"),
        )];
        let fresh = vec![bucket(
            "family_seven_day:gemini",
            5.0,
            Some("2030-06-08T00:00:00Z"),
        )];
        for m in [
            merge_antigravity_buckets_at([stale.clone(), fresh.clone()], now),
            merge_antigravity_buckets_at([fresh.clone(), stale.clone()], now),
        ] {
            assert_eq!(m.len(), 1);
            assert_eq!(m[0].used_pct, 5.0);
            assert_eq!(m[0].resets_at, Some(time("2030-06-08T00:00:00Z")));
        }
        // A bucket with no reset time counts as live.
        let m = merge_antigravity_buckets_at(
            [stale, vec![bucket("family_seven_day:gemini", 1.0, None)]],
            now,
        );
        assert_eq!(m[0].used_pct, 1.0);
        // Two expired buckets: the most used still wins.
        let m = merge_antigravity_buckets_at(
            [
                vec![bucket(
                    "family_five_hour:gemini",
                    20.0,
                    Some("2030-05-31T00:00:00Z"),
                )],
                vec![bucket(
                    "family_five_hour:gemini",
                    70.0,
                    Some("2030-05-30T00:00:00Z"),
                )],
            ],
            now,
        );
        assert_eq!(m[0].used_pct, 70.0);
    }

    #[test]
    fn missing_summary_families_come_from_the_probe() {
        let now = time("2030-06-01T00:00:00Z");
        let summary = vec![
            bucket("family_five_hour:claude_gpt", 10.0, None),
            bucket(
                "family_seven_day:claude_gpt",
                20.0,
                Some("2030-06-05T00:00:00Z"),
            ),
        ];
        let probe = vec![
            bucket("family_five_hour:claude_gpt", 99.0, None),
            bucket("family_five_hour:gemini", 30.0, None),
            bucket(
                "family_five_hour:gemini_argon",
                60.0,
                Some("2030-06-01T03:00:00Z"),
            ),
        ];
        let m = fill_missing_families(summary.clone(), probe.clone(), now);
        let keys: Vec<String> = m.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec![
                "family_five_hour:claude_gpt",
                "family_five_hour:gemini",
                "family_seven_day:claude_gpt",
            ]
        );
        let get = |k: &str| m.iter().find(|b| b.key.to_string() == k).unwrap();
        assert_eq!(
            get("family_five_hour:claude_gpt").used_pct,
            10.0,
            "summary wins"
        );
        assert_eq!(
            get("family_five_hour:gemini").used_pct,
            60.0,
            "argon folded in"
        );

        // A summary with its own gemini_argon family keeps the probe's split.
        let mut with_argon = summary;
        with_argon.push(bucket("family_seven_day:gemini_argon", 0.0, None));
        let m = fill_missing_families(with_argon, probe, now);
        let keys: Vec<String> = m.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec![
                "family_five_hour:claude_gpt",
                "family_five_hour:gemini",
                "family_seven_day:claude_gpt",
                "family_seven_day:gemini_argon",
            ]
        );
        assert_eq!(
            m.iter()
                .find(|b| b.key.to_string() == "family_five_hour:gemini")
                .unwrap()
                .used_pct,
            30.0
        );
    }

    fn ep(tier: Option<&str>, answer: Value) -> EndpointSummary {
        EndpointSummary {
            tier: tier.map(str::to_string),
            answer,
        }
    }

    fn workspace_daily() -> Value {
        json!({"groups": [
            {"displayName": "Gemini Models",
             "description": "Gemini quota plus optional admin-managed pay-as-you-go overages",
             "buckets": []},
            {"displayName": "Third-Party Models",
             "description": "Not included in base quota. Usage is billed pay-as-you-go."}
        ]})
    }

    fn starter_quota() -> Value {
        json!({"groups": [
            {"displayName": "Gemini Models",
             "description": "Models within this group: Gemini 4 Hydrogen",
             "buckets": [{"bucketId": "gemini-weekly", "window": "weekly",
                          "resetTime": "2099-01-08T00:00:00Z", "remainingFraction": 1.0}]}
        ]})
    }

    #[test]
    fn workspace_summary_is_unmetered_and_never_takes_the_starter_quota() {
        let ws = "ws-gemini-teams-premium-tier";
        let m = merge_endpoint_summaries(
            Some(ws),
            None,
            Some(0),
            vec![
                (0, ep(Some(ws), workspace_daily())),
                (1, ep(Some("free-tier"), starter_quota())),
            ],
        );
        assert!(m.unmetered);
        assert_eq!(m.dropped, 1);
        let keys: Vec<String> = m.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["family_seven_day:claude_gpt"]);
        assert!(is_plan_not_included(&m.buckets[0]));
        assert_ne!(
            m.buckets[0].ineligible_reason.as_deref(),
            Some(VALIDATION_REQUIRED)
        );
        assert!(!m.validation_required);

        // The prod endpoint's plan unknown (its loadCodeAssist failed): a
        // Workspace plan only counts endpoints that confirmed it.
        let m = merge_endpoint_summaries(
            Some(ws),
            None,
            Some(0),
            vec![
                (0, ep(Some(ws), workspace_daily())),
                (1, ep(None, starter_quota())),
            ],
        );
        assert!(m.unmetered);
        assert!(!has_gemini(&m.buckets));

        // Even confirmed, a Hydrogen-only group is the Starter Quota.
        let m = merge_endpoint_summaries(
            Some(ws),
            None,
            Some(0),
            vec![
                (0, ep(Some(ws), workspace_daily())),
                (1, ep(Some(ws), starter_quota())),
            ],
        );
        assert!(m.unmetered);
        assert!(!has_gemini(&m.buckets));
    }

    #[test]
    fn a_paid_plan_drops_free_tier_answers_and_keeps_its_own() {
        let ultra = json!({"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.0,
                 "resetTime": "2099-01-03T00:00:00Z"}]},
            {"displayName": "Claude and GPT models", "buckets": [
                {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1.0,
                 "resetTime": "2099-01-03T00:00:00Z"}]}
        ]});
        let m = merge_endpoint_summaries(
            Some("g1-ultra-tier"),
            None,
            Some(0),
            vec![
                (0, ep(Some("g1-ultra-tier"), ultra.clone())),
                (1, ep(Some("free-tier"), starter_quota())),
            ],
        );
        assert!(!m.unmetered);
        assert_eq!(m.dropped, 1);
        let gem = m
            .buckets
            .iter()
            .find(|b| b.key.to_string() == "family_seven_day:gemini")
            .unwrap();
        assert_eq!(gem.used_pct, 100.0);
        assert!(m.buckets.iter().all(|b| b.eligible));
        // Both endpoints on the same plan still merge as before.
        let m = merge_endpoint_summaries(
            Some("g1-ultra-tier"),
            None,
            Some(0),
            vec![
                (0, ep(Some("g1-ultra-tier"), ultra.clone())),
                (1, ep(Some("g1-ultra-tier"), ultra)),
            ],
        );
        assert_eq!((m.dropped, m.buckets.len()), (0, 2));
    }

    #[test]
    fn primary_unmetered_gemini_drops_other_endpoints_gemini_buckets() {
        // A paid, non-Workspace plan whose primary endpoint reports Gemini
        // unmetered next to pay-as-you-go third-party models.
        let m = merge_endpoint_summaries(
            Some("g1-pro-tier"),
            None,
            Some(0),
            vec![
                (0, ep(Some("g1-pro-tier"), workspace_daily())),
                (1, ep(None, starter_quota())),
            ],
        );
        assert!(m.unmetered);
        let keys: Vec<String> = m.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["family_seven_day:claude_gpt"]);
    }

    #[test]
    fn probe_fallback_keeps_a_plan_exclusion() {
        let now = time("2030-06-01T00:00:00Z");
        let prior = vec![plan_not_included_marker(ANTIGRAVITY_CLAUDE_GPT)];
        let probe = vec![
            bucket("family_five_hour:claude_gpt", 0.0, None),
            bucket("family_five_hour:gemini", 10.0, None),
        ];
        // The stored layout is the unmetered summary's (an exclusion, no
        // Gemini window): the probe's Gemini reading is dropped too.
        let m = preserve_summary_layout(&prior, probe.clone(), now);
        let keys: Vec<String> = m.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["family_seven_day:claude_gpt"]);
        assert!(is_plan_not_included(&m[0]));

        // A metered Gemini layout next to the exclusion keeps the probe's
        // Gemini windows.
        let mut metered = prior.clone();
        metered.push(bucket("family_five_hour:gemini", 0.0, None));
        let m = preserve_summary_layout(&metered, probe, now);
        let keys: Vec<String> = m.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec!["family_five_hour:gemini", "family_seven_day:claude_gpt"]
        );
        assert!(is_plan_not_included(&m[1]));
    }

    #[test]
    fn an_overages_group_never_wipes_a_paid_plans_third_party_quota() {
        // An Ultra summary with real Claude/GPT buckets plus an extra
        // bucketless group billed pay-as-you-go.
        let ultra = json!({"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.5,
                 "resetTime": "2099-01-03T00:00:00Z"}]},
            {"displayName": "Claude and GPT models", "buckets": [
                {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.8,
                 "resetTime": "2099-01-03T00:00:00Z"}]},
            {"displayName": "Third-Party Overages",
             "description": "Claude and GPT usage beyond your quota is billed pay-as-you-go."}
        ]});
        let tier = Some("g1-ultra-tier");
        let m = merge_endpoint_summaries(tier, None, Some(0), vec![(0, ep(tier, ultra.clone()))]);
        assert!(!m.unmetered);
        let third = m
            .buckets
            .iter()
            .find(|b| b.key.to_string() == "family_seven_day:claude_gpt")
            .unwrap();
        assert!(!is_plan_not_included(third));
        assert!(third.eligible);
        assert!((third.used_pct - 20.0).abs() < 1e-9);
        assert!(has_gemini(&m.buckets));

        // An overages note that names no third-party model is not one.
        let gemini_overages = json!({"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.5,
                 "resetTime": "2099-01-03T00:00:00Z"}]},
            {"displayName": "Overages", "description": "Billed pay-as-you-go."}
        ]});
        let m = merge_endpoint_summaries(tier, None, Some(0), vec![(0, ep(tier, gemini_overages))]);
        assert!(m.buckets.iter().all(|b| !is_plan_not_included(b)));

        // On a Workspace plan the pay-as-you-go group still excludes the
        // third-party models, whatever else is reported.
        let ws = Some("ws-gemini-teams-premium-tier");
        let m = merge_endpoint_summaries(ws, None, Some(0), vec![(0, ep(ws, ultra))]);
        let third = m
            .buckets
            .iter()
            .find(|b| b.key.scope.as_deref() == Some(ANTIGRAVITY_CLAUDE_GPT))
            .unwrap();
        assert!(is_plan_not_included(third));
    }

    #[test]
    fn a_stored_workspace_plan_stands_in_only_while_an_endpoint_named_none() {
        let ws = Some("ws-gemini-teams-premium-tier");
        let free = Some("free-tier".to_string());
        let named = Some("ws-gemini-teams-premium-tier".to_string());
        // Daily's loadCodeAssist failed (or named nothing): the stored plan
        // stands in, so prod's `free-tier` is never persisted over it.
        assert_eq!(stored_plan_stand_in(&[None, free.clone()], 2, ws), ws);
        assert_eq!(stored_plan_stand_in(std::slice::from_ref(&free), 2, ws), ws);
        // Every endpoint named a plan: theirs is the answer.
        assert_eq!(
            stored_plan_stand_in(&[free.clone(), free.clone()], 2, ws),
            None
        );
        assert_eq!(stored_plan_stand_in(&[named, free.clone()], 2, ws), None);
        // Nothing stored: nothing stands in.
        assert_eq!(
            stored_plan_stand_in(&[None, free.clone()], 2, Some(" ")),
            None
        );

        // Daily down entirely, prod naming `free-tier` with the Starter
        // Quota: the stored Workspace plan wins, and the Starter Quota is
        // dropped (so the poll falls back instead of reading 100% Gemini).
        let m = merge_endpoint_summaries(
            Some("free-tier"),
            stored_plan_stand_in(&[None, free], 2, ws),
            Some(1),
            vec![(1, ep(Some("free-tier"), starter_quota()))],
        );
        assert_eq!(m.plan.as_deref(), ws);
        assert!(!has_gemini(&m.buckets));
        assert_eq!(m.dropped, 1);
    }

    #[test]
    fn a_failed_daily_plan_lookup_never_brings_back_the_starter_quota() {
        // Daily's loadCodeAssist failed while its summary answered; prod
        // named `free-tier` (and won the plan) with the Starter Quota.
        let m = merge_endpoint_summaries(
            Some("free-tier"),
            None,
            Some(1),
            vec![
                (0, ep(None, workspace_daily())),
                (1, ep(Some("free-tier"), starter_quota())),
            ],
        );
        assert!(!has_gemini(&m.buckets), "{:?}", m.buckets);
        assert!(m.unmetered);
        assert_eq!(m.dropped, 1);
        let keys: Vec<String> = m.buckets.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(keys, vec!["family_seven_day:claude_gpt"]);

        // The stored Workspace plan stands while daily names none, and wins
        // over prod's `free-tier`.
        let ws = "ws-gemini-teams-premium-tier";
        let m = merge_endpoint_summaries(
            Some("free-tier"),
            Some(ws),
            Some(1),
            vec![
                (0, ep(None, workspace_daily())),
                (1, ep(Some("free-tier"), starter_quota())),
            ],
        );
        assert!(!has_gemini(&m.buckets));
        assert!(m.unmetered);
        assert_eq!(m.plan.as_deref(), Some(ws));

        // Daily named the Workspace plan while prod's loadCodeAssist won
        // with `free-tier`: any endpoint's paid plan counts.
        let m = merge_endpoint_summaries(
            Some("free-tier"),
            None,
            Some(1),
            vec![
                (0, ep(Some(ws), workspace_daily())),
                (1, ep(Some("free-tier"), starter_quota())),
            ],
        );
        assert!(!has_gemini(&m.buckets));
        assert!(m.unmetered);
        assert_eq!(m.plan.as_deref(), Some(ws));

        // A really free account (both endpoints say so, so no stored plan
        // stands in) keeps its Starter Quota.
        let m = merge_endpoint_summaries(
            Some("free-tier"),
            None,
            Some(0),
            vec![
                (0, ep(Some("free-tier"), starter_quota())),
                (1, ep(Some("free-tier"), starter_quota())),
            ],
        );
        assert!(has_gemini(&m.buckets));
        assert!(!m.unmetered);
        assert_eq!(m.plan, None);
    }

    #[test]
    fn probe_fallback_keeps_weekly_locks_and_the_gemini_layout() {
        let now = time("2030-06-01T00:00:00Z");
        let prior = vec![
            bucket(
                "family_five_hour:gemini",
                100.0,
                Some("2030-06-03T00:00:00Z"),
            ),
            bucket(
                "family_seven_day:gemini",
                100.0,
                Some("2030-06-03T00:00:00Z"),
            ),
            bucket(
                "family_seven_day:claude_gpt",
                40.0,
                Some("2030-05-31T00:00:00Z"),
            ),
            bucket("family_five_hour:claude_gpt", 10.0, None),
        ];
        let probe = vec![
            bucket(
                "family_five_hour:gemini_argon",
                0.0,
                Some("2030-06-01T05:00:00Z"),
            ),
            bucket("family_five_hour:claude_gpt", 15.0, None),
        ];
        let m = preserve_summary_layout(&prior, probe.clone(), now);
        let keys: Vec<String> = m.iter().map(|b| b.key.to_string()).collect();
        assert_eq!(
            keys,
            vec![
                "family_five_hour:claude_gpt",
                "family_five_hour:gemini",
                "family_seven_day:gemini",
            ],
            "argon folded into gemini, the live weekly lock kept, the reset one dropped"
        );
        let get = |k: &str| m.iter().find(|b| b.key.to_string() == k).unwrap();
        assert_eq!(get("family_seven_day:gemini").used_pct, 100.0);
        assert_eq!(get("family_five_hour:claude_gpt").used_pct, 15.0);

        // A probe that reports a weekly window itself wins over the stored one.
        let mut weekly_probe = probe.clone();
        weekly_probe.push(bucket(
            "family_seven_day:gemini",
            50.0,
            Some("2030-06-04T00:00:00Z"),
        ));
        let m = preserve_summary_layout(&prior, weekly_probe, now);
        let week = m
            .iter()
            .find(|b| b.key.to_string() == "family_seven_day:gemini")
            .unwrap();
        assert_eq!(week.used_pct, 50.0);

        // Nothing stored (or a stored gemini_argon family): the probe as is.
        assert_eq!(preserve_summary_layout(&[], probe.clone(), now), {
            let mut p = probe.clone();
            p.sort_by(|a, b| a.key.cmp(&b.key));
            p
        });
        let argon_prior = vec![bucket("family_five_hour:gemini_argon", 0.0, None)];
        let m = preserve_summary_layout(&argon_prior, probe, now);
        assert!(
            m.iter()
                .any(|b| b.key.to_string() == "family_five_hour:gemini_argon")
        );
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

    const FREE_LOG: &str = r#"2026-12-05 10:00:01,001 DEBUG agy: starting ACP server
2026-12-05 10:00:02,210 DEBUG agy: loadCodeAssist response: {'currentTier': {'id': 'free-tier', 'name': 'Antigravity', 'description': 'Free'}, 'allowedTiers': [{'id': 'free-tier'}], 'cloudaicompanionProject': 'p-1'}
2026-12-05 10:00:02,480 DEBUG agy: CCPA fetchAvailableModels raw response:
{
  "models": {
    "claude-opus-5-5": {"quotaInfo": {"remainingFraction": 0.4, "resetTime": "2030-01-01T05:00:00Z"}},
    "gpt-6-sol": {"quotaInfo": {"remainingFraction": 0.9, "resetTime": "2030-01-01T04:00:00Z"}},
    "gemini-4-flash": {"quotaInfo": {"remainingFraction": 1.0}},
    "gemini-4-argon": {"quotaInfo": {"remainingFraction": 0.75, "resetTime": "2030-01-01T03:00:00Z"}},
    "tab_flash_lite_preview": {"quotaInfo": {"remainingFraction": 0.0, "resetTime": "2030-01-01T01:00:00Z"}},
    "tab_jump_flash_lite_preview": {"quotaInfo": {"remainingFraction": 0.0}},
    "chat_internal_v2": {"recommended": false, "quotaInfo": {"remainingFraction": 0.1}}
  }
}
2026-12-05 10:00:02,500 DEBUG agy: session created
"#;

    #[test]
    fn extracts_quota_and_free_tier_from_debug_stderr() {
        let r = probe_result(
            &ProbeOutcome {
                stderr: FREE_LOG.into(),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(!r.passive && !r.needs_signin && !r.validation_required);
        assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));
        let mut keys: Vec<String> = r.buckets.iter().map(|b| b.key.to_string()).collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "family_five_hour:claude_gpt",
                "family_five_hour:gemini",
                "family_five_hour:gemini_argon"
            ],
            "tab_* and unrecommended unknown models are not agent quota"
        );
        let get = |k: &str| r.buckets.iter().find(|b| b.key.to_string() == k).unwrap();
        assert!((get("family_five_hour:claude_gpt").used_pct - 60.0).abs() < 1e-9);
        assert_eq!(get("family_five_hour:gemini").used_pct, 0.0);
    }

    #[test]
    fn paid_tier_wins_over_current_tier() {
        let log = "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}, 'paidTier': {'name': 'Pro', 'id': 'g1-pro-tier'}}\n";
        assert_eq!(extract_plan_tier(log).as_deref(), Some("g1-pro-tier"));
        let none =
            "loadCodeAssist response: {'currentTier': {'id': 'standard-tier'}, 'paidTier': None}\n";
        assert_eq!(extract_plan_tier(none).as_deref(), Some("standard-tier"));
        assert_eq!(extract_plan_tier("nothing here"), None);
    }

    #[test]
    fn tier_id_ignores_nested_ids_and_braces_in_strings() {
        // `privacyNotice` nests its own `id`, and the description holds braces
        // and an escaped quote, all before the tier's real top-level `id`.
        let log = "loadCodeAssist response: {'currentTier': {'privacyNotice': \
                   {'id': 'notice-1', 'showNotice': False}, 'description': \
                   'Free {tier} \\'id\\': \"x\" }{', 'id': 'free-tier', \
                   'name': 'Antigravity'}, 'allowedTiers': [{'id': 'other-tier'}], \
                   'paidTier': None}\n";
        assert_eq!(extract_plan_tier(log).as_deref(), Some("free-tier"));
        // A key that only appears inside a nested value or a string is not a tier.
        let nested = "loadCodeAssist response: {'meta': {'paidTier': {'id': 'nope'}}, \
                      'note': \"'paidTier': {'id': 'nope'}\", 'currentTier': {'id': 'standard-tier'}}\n";
        assert_eq!(extract_plan_tier(nested).as_deref(), Some("standard-tier"));
        // JSON quoting and non-string values parse too.
        let json_line = "loadCodeAssist response: {\"currentTier\": {\"rank\": 2, \
                         \"tags\": [\"a\", {\"id\": \"in-list\"}], \"id\": \"g1-pro-tier\"}}\n";
        assert_eq!(extract_plan_tier(json_line).as_deref(), Some("g1-pro-tier"));
        // Unbalanced text is not guessed at.
        assert_eq!(
            extract_plan_tier("loadCodeAssist response: {'currentTier': {'id': 'x'\n"),
            None
        );
    }

    #[test]
    fn interleaved_log_lines_do_not_break_models_extraction() {
        // A marker followed by an unrelated log line (with its own JSON-looking
        // braces) is skipped; the later marker with the real response wins.
        let log = "CCPA fetchAvailableModels raw response:\n\
                   2026-12-05 10:00:02,481 DEBUG agy: telemetry {\"event\": \"noise\"}\n\
                   2026-12-05 10:00:02,482 DEBUG agy: CCPA fetchAvailableModels raw response:\n\
                   {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.3}}}}\n";
        let v = extract_models_json(log).unwrap();
        assert_eq!(
            v.pointer("/models/gemini-4-neon/quotaInfo/remainingFraction"),
            Some(&json!(0.3))
        );
        // A spurious marker followed by unrelated JSON is never taken as quota.
        let spurious = "CCPA fetchAvailableModels raw response: failed, retrying\n\
                        DEBUG agy: config {\"event\": \"noise\"}\n";
        assert!(extract_models_json(spurious).is_none());
        // Whitespace (including newlines) between marker and object is fine.
        assert!(
            extract_models_json("CCPA fetchAvailableModels raw response: \n\t {\"models\": {}}")
                .is_some()
        );
    }

    #[test]
    fn business_marker_and_latest_response_win() {
        let log = "CCPA fetchAvailableModels raw response: {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.5}}}}\n\
                   CCPA fetchAvailableModels (business) raw response: {\"models\": {\"gemini-4-neon\": {\"quotaInfo\": {\"remainingFraction\": 0.2}}}}\n";
        let v = extract_models_json(log).unwrap();
        assert_eq!(
            v.pointer("/models/gemini-4-neon/quotaInfo/remainingFraction"),
            Some(&json!(0.2))
        );
        // A response cut off mid-object is not quota yet.
        assert!(
            extract_models_json("CCPA fetchAvailableModels raw response:\n{\"models\": {")
                .is_none()
        );
    }

    #[test]
    fn browser_login_means_signin_and_validation_is_flagged() {
        // Strong evidence means a sign-in even with a fresh token.
        for marker in SIGNIN_MARKERS {
            for fresh in [true, false] {
                let r = probe_result(
                    &ProbeOutcome {
                        stderr: format!("x\n{marker}: please open a browser\n"),
                        ..Default::default()
                    },
                    fresh,
                )
                .unwrap();
                assert!(r.needs_signin, "{marker} fresh={fresh}");
            }
        }
        let r = probe_result(
            &ProbeOutcome {
                stderr: "error: VALIDATION_REQUIRED: verify your account\n".into(),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(r.validation_required && r.passive && r.buckets.is_empty());
        let unauthenticated = ProbeOutcome {
            rpc_error: Some("Unauthenticated: not logged in".into()),
            ..Default::default()
        };
        assert!(probe_result(&unauthenticated, false).unwrap().needs_signin);
        // With a token pill-router just confirmed, the same answer is retried.
        assert!(probe_result(&unauthenticated, true).is_err());
    }

    #[test]
    fn refresh_error_with_a_fresh_token_is_transient() {
        let o = ProbeOutcome {
            stderr: "google.auth.exceptions.RefreshError: ('backendError', 503)\n".into(),
            ..Default::default()
        };
        let e = probe_result(&o, true).unwrap_err();
        assert!(matches!(e, PollError::Other(_)), "{e:?}");
        // Without a known-fresh token it still means a sign-in.
        assert!(probe_result(&o, false).unwrap().needs_signin);
        // Revocation evidence alongside it is a sign-in either way.
        let revoked = ProbeOutcome {
            stderr: "RefreshError: ('invalid_grant: Token has been expired or revoked.')\n".into(),
            ..Default::default()
        };
        assert!(probe_result(&revoked, true).unwrap().needs_signin);
        // Quota that arrived anyway proves the token works.
        let with_quota = ProbeOutcome {
            stderr: format!("RefreshError: transient\n{FREE_LOG}"),
            ..Default::default()
        };
        let r = probe_result(&with_quota, true).unwrap();
        assert!(!r.needs_signin && !r.buckets.is_empty());
    }

    #[test]
    fn no_quota_in_the_logs_keeps_harness_state() {
        let r = probe_result(
            &ProbeOutcome {
                stderr: "loadCodeAssist response: {'currentTier': {'id': 'free-tier'}}\n".into(),
                ..Default::default()
            },
            true,
        )
        .unwrap();
        assert!(r.passive && !r.needs_signin);
        assert_eq!(r.plan_tier.as_deref(), Some("free-tier"));
        assert!(
            probe_result(&ProbeOutcome::default(), true)
                .unwrap()
                .passive
        );
    }

    #[test]
    fn freshness_needs_a_known_future_expiry() {
        let at = |expires_at| OAuthCredential {
            access_token: "at".into(),
            expires_at,
            ..Default::default()
        };
        let now = chrono::Utc::now();
        assert!(token_is_fresh(&at(Some(now + chrono::Duration::hours(1)))));
        assert!(!token_is_fresh(&at(Some(
            now + chrono::Duration::seconds(5)
        ))));
        assert!(!token_is_fresh(&at(Some(now - chrono::Duration::hours(1)))));
        assert!(!token_is_fresh(&at(None)));
    }

    #[cfg(unix)]
    #[test]
    fn probe_homes_are_private_and_crash_leftovers_are_swept() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let homes = data.path().join(PROBE_HOMES_DIR);
        std::fs::create_dir_all(homes.join("agqLEFTOVER/.gemini")).unwrap();
        std::fs::write(homes.join("agqLEFTOVER/.gemini/acp_token.json"), "rt").unwrap();
        std::fs::create_dir_all(homes.join("keep-me")).unwrap();

        let cfg = ConfigStore::new(Default::default(), None).unwrap();
        let p = AntigravityPoller::new(cfg, data.path());
        assert!(
            !homes.join("agqLEFTOVER").exists(),
            "stale probe home removed"
        );
        assert!(
            homes.join("keep-me").exists(),
            "only agq* entries are swept"
        );

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let home = p.probe_home().unwrap();
        assert!(home.path().starts_with(&homes));
        assert_eq!(mode(home.path()), 0o700);
        assert_eq!(mode(&homes), 0o700);
        assert_eq!(mode(&data.path().join("tmp")), 0o700);

        let (slot_a, a) = p.unpack_slot().unwrap();
        let (_slot_b, b) = p.unpack_slot().unwrap();
        assert_ne!(a, b, "concurrent probes never share an unpack dir");
        assert_eq!(mode(&a), 0o700);
        assert!(p.unpack_slot().is_err(), "one slot per probe permit");
        drop(slot_a);
        std::fs::write(a.join("leftover.txt"), "x").unwrap();
        let (_again, c) = p.unpack_slot().unwrap();
        assert_eq!(a, c, "a freed slot is reused");
        assert_eq!(
            std::fs::read_dir(&c).unwrap().count(),
            0,
            "a slot is emptied before the next probe uses it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn startup_wipes_slot_dirs_without_following_symlinks() {
        let data = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("keep.txt"), "x").unwrap();
        let slot = data.path().join(PROBE_UNPACK_DIR).join("0");
        std::fs::create_dir_all(slot.join("unpacked_1/lib")).unwrap();
        std::fs::write(slot.join("cacerts_resource_1.txt"), "x").unwrap();
        std::os::unix::fs::symlink(outside.path(), slot.join("link")).unwrap();

        let cfg = ConfigStore::new(Default::default(), None).unwrap();
        let p = AntigravityPoller::new(cfg, data.path());
        assert_eq!(
            std::fs::read_dir(data.path().join(PROBE_UNPACK_DIR))
                .unwrap()
                .count(),
            0,
            "leftovers from an earlier run are removed"
        );
        assert!(
            outside.path().join("keep.txt").exists(),
            "symlink not followed"
        );
        let (_slot, dir) = p.unpack_slot().unwrap();
        assert_eq!(dir, slot, "the slot dir is recreated on use");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn tab_models_with_an_explicit_family_are_still_skipped() {
        let r = parse_antigravity_quota(&json!({"models": {
            "tab_flash_lite_preview": {"family": "gemini", "quotaInfo": {"remainingFraction": 0.0}},
            "mystery-model": {"family": "gemini", "recommended": false, "quotaInfo": {"remainingFraction": 0.5}}
        }}));
        // An explicit family keeps an unrecommended model; a tab_* key never counts.
        assert_eq!(r.buckets.len(), 1);
        assert_eq!(r.buckets[0].used_pct, 50.0);
    }

    #[test]
    fn probe_home_gets_settings_and_the_current_token_only() {
        let acct = tempfile::tempdir().unwrap();
        let probe = tempfile::tempdir().unwrap();
        let acp = acct.path().join(ANTIGRAVITY_ACP_DIR);
        std::fs::create_dir_all(&acp).unwrap();
        std::fs::write(acp.join("settings.json"), r#"{"theme": "dark"}"#).unwrap();
        std::fs::write(
            acct.path().join(ANTIGRAVITY_TOKEN_FILE),
            serde_json::to_vec(&json!({
                "type": "authorized_user",
                "token": "old-at",
                "refresh_token": "rt-1",
                "token_uri": "https://issuer.example/token",
                "client_id": "issuer-id",
                "client_secret": "issuer-secret",
                "project_id": "p-1",
                "scopes": ["openid", "https://www.googleapis.com/auth/cloud-platform"]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(acct.path().join("conversations")).unwrap();
        let expires = chrono::Utc::now() + chrono::Duration::hours(1);
        let cred = OAuthCredential {
            access_token: "fresh-at".into(),
            refresh_token: Some("rt-1".into()),
            expires_at: Some(expires),
            ..Default::default()
        };
        prepare_probe_home(probe.path(), acct.path(), &cred, None).unwrap();
        let read = |rel: &str| -> Value {
            serde_json::from_slice(&std::fs::read(probe.path().join(rel)).unwrap()).unwrap()
        };
        let settings = read(&format!("{ANTIGRAVITY_ACP_DIR}/settings.json"));
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["auth"]["type"], "oauth-personal");
        let token = read(ANTIGRAVITY_TOKEN_FILE);
        assert_eq!(token["token"], "fresh-at");
        assert_eq!(token["client_id"], "issuer-id");
        assert_eq!(token["token_uri"], "https://issuer.example/token");
        // Everything the server needs to refresh with the issuing client.
        assert_eq!(token["refresh_token"], "rt-1");
        assert_eq!(token["client_secret"], "issuer-secret");
        assert_eq!(token["project_id"], "p-1");
        assert_eq!(
            token["scopes"],
            json!(["openid", "https://www.googleapis.com/auth/cloud-platform"])
        );
        let expiry = token["expiry"].as_str().unwrap();
        let parsed = chrono::DateTime::parse_from_rfc3339(expiry).unwrap();
        assert!((parsed.timestamp() - expires.timestamp()).abs() <= 1);
        assert!(!probe.path().join("conversations").exists());
    }

    fn loaded(v: Value) -> (Option<String>, Option<String>, OnboardPlan) {
        match code_assist_of(&v) {
            CodeAssist::Loaded {
                project,
                tier,
                onboard,
            } => (project, tier, onboard),
            other => panic!("not loaded: {other:?}"),
        }
    }

    fn managed(t: &str) -> OnboardPlan {
        OnboardPlan::Managed(t.into())
    }

    fn ineligible(p: &OnboardPlan) -> bool {
        matches!(p, OnboardPlan::Ineligible(_))
    }

    #[test]
    fn code_assist_names_the_project_and_the_onboarding_plan() {
        let (p, t, _) = loaded(json!({"cloudaicompanionProject": "p-1",
            "currentTier": {"id": "free-tier"}}));
        assert_eq!(p.as_deref(), Some("p-1"));
        assert_eq!(t.as_deref(), Some("free-tier"));
        let (p, _, _) = loaded(
            json!({"cloudaicompanionProject": {"id": " p-2 ", "name": "x"},
            "currentTier": {"id": "free-tier"}}),
        );
        assert_eq!(p.as_deref(), Some("p-2"));
        // Never onboarded: the default allowed tier when Google manages it.
        let (p, t, o) = loaded(json!({"allowedTiers": [
            {"id": "standard-tier", "userDefinedCloudaicompanionProject": true},
            {"id": "free-tier", "isDefault": true}]}));
        assert_eq!((p, t), (None, None));
        assert_eq!(o, managed("free-tier"));
        // A default tier that wants the user's own project: free-tier instead.
        let (_, _, o) = loaded(json!({"allowedTiers": [
            {"id": "standard-tier", "isDefault": true, "userDefinedCloudaicompanionProject": true},
            {"id": "free-tier"}]}));
        assert_eq!(o, managed("free-tier"));
    }

    #[test]
    fn accounts_onboarding_cannot_help_are_ineligible() {
        // Already on a plan without a project: needs its own Cloud project.
        let (p, _, o) = loaded(json!({"currentTier": {"id": "standard-tier"},
            "allowedTiers": [{"id": "free-tier", "isDefault": true}]}));
        assert_eq!(p, None);
        assert!(ineligible(&o), "{o:?}");
        // Only tiers that need a user-supplied project.
        let (_, _, o) = loaded(json!({"allowedTiers": [
            {"id": "standard-tier", "isDefault": true, "userDefinedCloudaicompanionProject": true},
            {"id": "free-tier", "userDefinedCloudaicompanionProject": true}]}));
        assert!(ineligible(&o), "{o:?}");
        // Nothing offered (no "first allowed tier" guess), with Google's reason.
        let (_, _, o) = loaded(json!({"allowedTiers": [{"id": "standard-tier"}],
            "ineligibleTiers": [{"reasonMessage": "not available in your region"}]}));
        match o {
            OnboardPlan::Ineligible(why) => assert!(why.contains("not available in your region")),
            other => panic!("{other:?}"),
        }
        let (_, _, o) = loaded(json!({"cloudaicompanionProject": ""}));
        assert!(ineligible(&o), "{o:?}");
    }

    #[test]
    fn onboarding_operations_are_read_until_done() {
        assert_eq!(
            onboarding_of(&json!({"done": true, "response": {
                "cloudaicompanionProject": {"id": "p-9", "name": "p-9"}}})),
            Onboarding::Project("p-9".into())
        );
        assert_eq!(
            onboarding_of(&json!({"cloudaicompanionProject": "p-8"})),
            Onboarding::Project("p-8".into())
        );
        assert_eq!(
            onboarding_of(&json!({"done": true, "response": {}})),
            Onboarding::Done
        );
        assert_eq!(
            onboarding_of(&json!({"done": true, "error": {"code": 13, "message": "backend"}})),
            Onboarding::Error("backend".into())
        );
        assert_eq!(
            onboarding_of(&json!({"name": "operations/1", "done": false})),
            Onboarding::Pending
        );
        assert_eq!(onboarding_of(&json!({})), Onboarding::Pending);
    }

    #[test]
    fn project_problems_are_plain_english() {
        for l in [
            ProjectLookup::Missing("https://x: onboardUser refused: HTTP 400".into()),
            ProjectLookup::ValidationRequired,
            ProjectLookup::Unauthorized,
            ProjectLookup::Pending("onboardUser still running".into()),
            ProjectLookup::Failed("loadCodeAssist failed: https://x: HTTP 503".into()),
            ProjectLookup::Disabled,
        ] {
            let p = l.problem().unwrap();
            for jargon in [
                "http",
                "loadCodeAssist",
                "onboardUser",
                "Cloud Code",
                "sign in",
            ] {
                assert!(!p.contains(jargon), "{p}");
            }
        }
        assert_eq!(ProjectLookup::Found("p".into()).problem(), None);
    }

    /// The poller path (`ensure_with` reusing its `loadCodeAssist` answer)
    /// reaches `onboardUser` without the free function's switch check: the
    /// check inside the lock is what stops a waiter queued before the switch
    /// was turned off.
    #[tokio::test]
    async fn a_queued_known_answer_never_onboards_once_the_switch_is_off() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new().fallback({
            let calls = calls.clone();
            move || {
                let calls = calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"done": true,
                        "response": {"cloudaicompanionProject": "p-onboarded"}}))
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let data = tempfile::tempdir().unwrap();
        let cfg = ConfigStore::new(Default::default(), None).unwrap();
        assert!(antigravity_cloud_code_enabled(&cfg));
        let d = ProjectDiscovery::new(
            reqwest::Client::new(),
            cfg.clone(),
            None,
            data.path(),
            Duration::from_secs(10),
        )
        .with_endpoints(vec![base])
        .with_pacing(OnboardPacing {
            attempts: 1,
            interval: Duration::ZERO,
        });
        let home = account_home(data.path(), SubscriptionProvider::Antigravity, "ag1");
        let lock = crate::antigravity_project::discovery_lock(&home);
        let held = lock.lock().await;
        let known = CodeAssist::Loaded {
            project: None,
            tier: None,
            onboard: OnboardPlan::Managed(FREE_TIER.into()),
        };
        let queued = tokio::spawn({
            let d = d.clone();
            async move { d.ensure_with("ag1", "tok", Some(known)).await }
        });
        // Let it pass the outer check and queue on the held lock.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!queued.is_finished());
        cfg.update(|c| {
            c.pollers.antigravity_quota_summary = false;
            Ok(())
        })
        .unwrap();
        drop(held);
        assert_eq!(queued.await.unwrap(), ProjectLookup::Disabled);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no onboardUser call");
    }

    // ---- plan details, per-model Workspace quota, redacted dumps ----

    #[test]
    fn plan_details_read_credits_notes_availability_and_banked_resets() {
        let assist = json!({
            "cloudaicompanionProject": "p-secret",
            "isWorkspaceUser": true,
            "paidTier": {"id": "ws-gemini-teams-premium-tier",
                         "availableCredits": [
                             {"creditType": "GOOGLE_ONE_AI", "creditAmount": "1000",
                              "minimumCreditAmountForUsage": 50},
                             {"creditAmount": 3},
                             {"creditType": "person@example.invalid", "creditAmount": 1}
                         ],
                         "quotaAccessOverride": {"label": "  Admin-managed quota ",
                                                 "description": ""}}
        });
        let summary = json!({
            "groups": [],
            "modelAvailabilities": {
                "gemini-4-neon": {"state": "USAGE_LIMIT_REACHED", "explanation": "Limit reached"},
                "gemini-4-carbon": {}
            },
            "bankedResets": [
                {"resetId": "r-secret", "displayLabel": "Weekly reset",
                 "expireTime": "2030-12-20T00:00:00Z", "claimable": true,
                 "remainingCount": "3", "bucketIds": ["gemini-weekly"]},
                "not an object"
            ]
        });
        let d = plan_details_of(Some(&assist), Some(&summary));
        assert_eq!(d.is_workspace_user, Some(true));
        assert_eq!(
            d.available_credits,
            vec![PlanCredit {
                credit_type: "GOOGLE_ONE_AI".into(),
                amount: Some(1000.0),
                minimum_for_usage: Some(50.0),
            }],
            "an unnamed or sensitive credit is dropped"
        );
        assert_eq!(
            d.quota_access_override,
            Some(PlanNotice {
                label: Some("Admin-managed quota".into()),
                description: None,
            })
        );
        assert_eq!(d.model_availabilities.len(), 2);
        let neon = d
            .model_availabilities
            .iter()
            .find(|m| m.model == "gemini-4-neon")
            .unwrap();
        assert_eq!(neon.state.as_deref(), Some("USAGE_LIMIT_REACHED"));
        assert_eq!(neon.explanation.as_deref(), Some("Limit reached"));
        assert_eq!(d.banked_resets.len(), 1);
        let r = &d.banked_resets[0];
        assert_eq!(r.label.as_deref(), Some("Weekly reset"));
        assert_eq!(r.claimable, Some(true));
        assert_eq!(r.remaining_count, Some(3));
        assert_eq!(r.expires_at, Some(time("2030-12-20T00:00:00Z")));
        let stored = serde_json::to_string(&d).unwrap();
        for leak in ["p-secret", "r-secret", "@"] {
            assert!(!stored.contains(leak), "{leak} in {stored}");
        }
        // Nothing to read: empty details.
        assert!(plan_details_of(None, None).is_empty());
        assert!(
            plan_details_of(Some(&json!({"paidTier": {"id": "g1-ultra-tier"}})), None).is_empty()
        );
    }

    #[test]
    fn long_plan_text_is_capped() {
        let long = "x".repeat(MAX_PLAN_TEXT * 2);
        let d = plan_details_of(Some(&json!({"quotaAccessOverride": {"label": long}})), None);
        let label = d.quota_access_override.unwrap().label.unwrap();
        assert_eq!(label.chars().count(), MAX_PLAN_TEXT);
    }

    #[test]
    fn per_model_quota_gives_gemini_family_windows_only() {
        let now = time("2030-12-05T12:00:00Z");
        let v = json!({"buckets": [
            {"modelId": "gemini-4-neon", "remainingFraction": 0.6, "resetTime": "2030-12-05T14:00:00Z"},
            {"modelId": "gemini-4-neon-thinking", "remainingFraction": 0.2, "resetTime": "2030-12-05T15:00:00Z"},
            {"modelId": "gemini-4-carbon", "resetTime": "2030-12-06T12:00:00Z"},
            {"modelId": "gemini-4-flash", "remainingFraction": 0.995},
            {"modelId": "gemini-4-hydrogen", "remainingFraction": 0.0, "resetTime": "2030-12-06T12:00:00Z"},
            {"modelId": "claude-opus-5-5", "remainingFraction": 0.0},
            {"modelId": "tab_flash_lite", "remainingFraction": 0.0},
            {"remainingFraction": 0.0}
        ]});
        let models = user_quota_models(&v);
        assert_eq!(models.len(), 6, "{models:?}");
        let b = user_quota_buckets(&models, now);
        let got: Vec<(String, f64, Option<chrono::DateTime<chrono::Utc>>)> = b
            .iter()
            .map(|b| (b.key.to_string(), b.used_pct, b.resets_at))
            .collect();
        assert_eq!(
            got,
            vec![
                // Neon models: most used, earliest reset, 3h out: a 5h window.
                (
                    "family_five_hour:gemini_argon".into(),
                    80.0,
                    Some(time("2030-12-05T14:00:00Z"))
                ),
                // Carbon spent (a reset, no fraction) beside a barely used
                // Flash; a day out: a weekly-class window.
                (
                    "family_seven_day:gemini".into(),
                    100.0,
                    Some(time("2030-12-06T12:00:00Z"))
                ),
            ]
        );
        assert!(b.iter().all(|b| b.eligible));
        // A family with no reset reads as a weekly-class window.
        let fresh = user_quota_models(&json!({"buckets": [
            {"modelId": "gemini-4-carbon", "remainingFraction": 1.0}
        ]}));
        let b = user_quota_buckets(&fresh, now);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].key.to_string(), "family_seven_day:gemini");
        assert_eq!(b[0].used_pct, 0.0);
        // Nothing usable in the answer: no window.
        assert!(user_quota_buckets(&user_quota_models(&json!({})), now).is_empty());
        assert!(user_quota_buckets(&user_quota_models(&json!({"buckets": {}})), now).is_empty());
    }

    #[test]
    fn debug_dumps_hide_projects_emails_tokens_and_ids() {
        let raw = json!({
            "cloudaicompanionProject": {"id": "p-secret", "name": "projects/p-secret"},
            "currentTier": {"id": "ws-gemini-teams-premium-tier", "name": "Gemini Teams Premium"},
            "isWorkspaceUser": true,
            "gcpManaged": false,
            "manageSubscriptionUri": "https://example.invalid/?u=person%40example.invalid",
            "note": "contact person@example.invalid today",
            "accessToken": "ya29.secret",
            "auth": "Bearer ya29.secret",
            "licenses": [{"organizationDisplayName": "Example Org", "projectId": "p-2"}],
            "groups": [{"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "remainingFraction": 0.5, "resetTime": "2030-12-08T07:11:18Z"}
            ]}],
            "bankedResets": [{"resetId": "r-1", "displayLabel": "Weekly reset", "remainingCount": 2}],
            "buckets": [{"modelId": "gemini-4-neon", "tokenType": "REQUESTS"}],
            "userTier": "ws-gemini-teams-premium-tier"
        });
        let d = redact_dump(&raw);
        let text = d.to_string();
        for leak in [
            "p-secret",
            "p-2",
            "person",
            "%40",
            "ya29",
            "r-1",
            "Example Org",
        ] {
            assert!(!text.contains(leak), "{leak} in {text}");
        }
        assert_eq!(d["cloudaicompanionProject"], json!("[redacted]"));
        assert_eq!(d["note"], json!("contact [redacted] today"));
        assert_eq!(d["auth"], json!("Bearer [redacted]"));
        assert_eq!(d["manageSubscriptionUri"], json!("[redacted]"));
        assert_eq!(
            scrub_text("mail\tperson@example.invalid\nnow"),
            "mail\t[redacted]\nnow"
        );
        // The shape and the plain labels stay readable.
        assert_eq!(
            d["currentTier"]["id"],
            json!("ws-gemini-teams-premium-tier")
        );
        assert_eq!(d["isWorkspaceUser"], json!(true));
        assert_eq!(d["groups"][0]["displayName"], json!("Gemini Models"));
        assert_eq!(
            d["groups"][0]["buckets"][0]["bucketId"],
            json!("gemini-weekly")
        );
        assert_eq!(
            d["groups"][0]["buckets"][0]["remainingFraction"],
            json!(0.5)
        );
        assert_eq!(d["bankedResets"][0]["displayLabel"], json!("Weekly reset"));
        assert_eq!(d["buckets"][0]["modelId"], json!("gemini-4-neon"));
        assert_eq!(d["buckets"][0]["tokenType"], json!("REQUESTS"));
    }

    #[test]
    fn ultra_summary_windows_ignore_the_newly_read_fields() {
        let plain = weekly_spent_summary();
        let mut extra = plain.clone();
        extra["modelAvailabilities"] = json!({"gemini-4-neon": {"state": "USAGE_LIMIT_REACHED"}});
        extra["bankedResets"] = json!([{"resetId": "r", "ineligibleReason": "PLAN_MANAGER_ONLY",
                                        "bucketIds": ["gemini-weekly"], "remainingCount": 1}]);
        for g in extra["groups"].as_array_mut().unwrap() {
            for b in g["buckets"].as_array_mut().unwrap() {
                b["remainingAmount"] = json!("7");
            }
        }
        let merge = |v: &Value| {
            merge_endpoint_summaries(
                Some("g1-ultra-tier"),
                None,
                Some(0),
                vec![(0, ep(Some("g1-ultra-tier"), v.clone()))],
            )
        };
        let (a, b) = (merge(&plain), merge(&extra));
        assert_eq!(a.buckets, b.buckets);
        assert_eq!(a.unmetered, b.unmetered);
        assert_eq!(a.validation_required, b.validation_required);
        assert_eq!(a.kept, vec![0]);
        assert!(!b.buckets.is_empty());
        assert_eq!(
            parse_antigravity_quota(&plain).buckets,
            parse_antigravity_quota(&extra).buckets
        );
    }

    #[test]
    fn plan_details_come_from_the_answer_naming_the_plan() {
        let free =
            json!({"paidTier": {"id": "free-tier", "quotaAccessOverride": {"label": "Starter"}}});
        let ws = json!({"paidTier": {"id": "ws-gemini-teams-premium-tier",
                                     "quotaAccessOverride": {"label": "Admin-managed"}}});
        let answers = vec![
            CloudCodeAnswer::Ok(free.clone()),
            CloudCodeAnswer::Ok(ws.clone()),
        ];
        assert_eq!(
            plan_assist_answer(&answers, Some(0), Some("ws_gemini_teams_premium_tier")),
            Some(&ws)
        );
        assert_eq!(plan_assist_answer(&answers, Some(0), None), Some(&free));
        assert_eq!(
            plan_assist_answer(&answers, Some(0), Some("g1-ultra-tier")),
            Some(&free)
        );
        assert_eq!(
            plan_assist_answer(&[CloudCodeAnswer::Unauthorized], Some(0), None),
            None
        );
        assert!(same_tier(
            "WS-Gemini-Teams-Premium-Tier",
            "ws_gemini_teams_premium_tier"
        ));
        assert!(!same_tier(
            "ws-gemini-teams-standard-tier",
            "ws-gemini-teams-premium-tier"
        ));
    }
}
