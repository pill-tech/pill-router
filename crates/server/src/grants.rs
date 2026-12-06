//! Antigravity OAuth token grants (data plane).
//!
//! `POST /v1/grants/antigravity` leases a short-lived Google OAuth access
//! token of one pooled Antigravity account, so a remote caller can run the
//! official Antigravity ACP server itself (`oauth-personal`) and talk to
//! Google directly. Only the access token and non-secret metadata ever leave
//! the router: the refresh token and the OAuth client secret stay in the
//! vault and the account home.
//!
//! `POST /v1/grants/antigravity/feedback` reports how a leased token fared
//! (`rate_limited`, `unauthorized`, `ok`), so the next grant rotates away from
//! a limited account.
//!
//! Both routes sit behind the data-plane gate (`api_gate`) and the
//! subscription refusal ([`crate::guard::subscription_refusal`]).

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::sync::Arc;

use pill_router_acp::harness::ANTIGRAVITY_TOKEN_FILE;
use pill_router_acp::{AcpError, HarnessManager, account_home};
use pill_router_core::config::AccountConfig;
use pill_router_core::quota::{AccountQuota, Eligibility};
use pill_router_core::routing::{
    LockKind, ModelPoolRouter, PlannedTierKind, QuotaLock, SessionKey, SessionKeySource,
    TierTarget, account_key,
};
use pill_router_core::{CallerIdentity, ConfigStore, Database, RouterConfig, SubscriptionProvider};

use crate::auth::AuthState;

const AG: SubscriptionProvider = SubscriptionProvider::Antigravity;

/// Body limit of both grant routes.
pub const GRANT_BODY_LIMIT: usize = 64 * 1024;
/// Token endpoint reported when the account home names none.
pub const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
/// A granted access token is valid for at least this long.
pub const MIN_GRANT_VALIDITY_SECS: i64 = 30;
/// Lock on an account whose token could not be made fresh.
const TOKEN_UNAVAILABLE_LOCK_SECS: i64 = 60;
/// `rate_limited` feedback without `retry_after_secs`.
const DEFAULT_RATE_LIMIT_SECS: u64 = 60;
/// Longest lock a `rate_limited` feedback may install.
const MAX_RATE_LIMIT_SECS: u64 = 24 * 3600;
/// Affinity namespace of grants requested without a model.
const DEFAULT_AFFINITY_MODEL: &str = "antigravity";

/// Lock reasons installed by the grant broker that do not mean the account is
/// rate limited (they surface as 503, not 429).
const REASON_NEEDS_SIGNIN: &str = "grant:needs_signin";
const REASON_TOKEN_UNAVAILABLE: &str = "grant:token_unavailable";
const REASON_UNAUTHORIZED: &str = "grant:unauthorized";
/// Lock reason of `rate_limited` feedback.
const REASON_RATE_LIMITED: &str = "grant:rate_limited";

/// Everything the grant routes need.
#[derive(Clone)]
pub struct GrantState {
    pub config: ConfigStore,
    pub db: Database,
    pub pool: Arc<ModelPoolRouter>,
    pub harness: Arc<HarnessManager>,
    pub auth: AuthState,
}

/// The two grant routes (mounted on the data plane, behind `api_gate`).
pub fn router(state: GrantState) -> Router {
    Router::new()
        .route("/v1/grants/antigravity", post(grant))
        .route("/v1/grants/antigravity/feedback", post(feedback))
        .layer(axum::extract::DefaultBodyLimit::max(GRANT_BODY_LIMIT))
        .with_state(state)
}

fn json_error(status: StatusCode, kind: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"error": {"type": kind, "message": message}})),
    )
        .into_response()
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// Parse a JSON object body (an empty body reads as `{}`).
fn parse_object<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    let v: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "request body must be a JSON object",
            )
        })?
    };
    if !v.is_object() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "request body must be a JSON object",
        ));
    }
    serde_json::from_value(v).map_err(|e| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!("invalid request: {e}"),
        )
    })
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GrantRequest {
    model: Option<String>,
    session: Option<String>,
    exclude_accounts: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct FeedbackRequest {
    account_id: Option<String>,
    outcome: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    retry_after_secs: Option<u64>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
}

/// Whether `route` has a subscription tier served by Antigravity accounts.
fn antigravity_route<'a>(
    cfg: &'a RouterConfig,
    model: Option<&str>,
) -> Option<&'a pill_router_core::routing::ModelRoute> {
    let route = cfg.route(model?)?;
    route
        .tiers
        .iter()
        .any(|t| matches!(&t.target, TierTarget::SubscriptionPool { provider, .. } if *provider == AG))
        .then_some(route)
}

/// The affinity namespace of a grant (and of its feedback).
fn affinity_model(cfg: &RouterConfig, model: Option<&str>) -> String {
    match (antigravity_route(cfg, model), model) {
        (Some(route), _) => route.model.clone(),
        (None, Some(m)) => m.to_string(),
        (None, None) => DEFAULT_AFFINITY_MODEL.to_string(),
    }
}

fn session_key(value: &str) -> SessionKey {
    SessionKey {
        value: value.to_string(),
        source: SessionKeySource::Body,
        field: "session".into(),
    }
}

fn is_antigravity(cfg: &RouterConfig, id: &str) -> Option<AccountConfig> {
    cfg.account(id).filter(|a| a.provider == AG).cloned()
}

/// The Antigravity accounts a grant for `model` may draw from (enabled only):
/// the route's Antigravity tiers, else every Antigravity account.
fn scope_accounts(cfg: &RouterConfig, model: Option<&str>) -> Vec<AccountConfig> {
    let mut out: Vec<AccountConfig> = Vec::new();
    let mut push = |a: &AccountConfig| {
        if a.provider == AG && a.enabled && !out.iter().any(|o| o.id == a.id) {
            out.push(a.clone());
        }
    };
    match antigravity_route(cfg, model) {
        Some(route) => {
            for t in &route.tiers {
                if let TierTarget::SubscriptionPool {
                    provider, accounts, ..
                } = &t.target
                {
                    if *provider != AG {
                        continue;
                    }
                    if accounts.is_empty() {
                        cfg.accounts.iter().for_each(&mut push);
                    } else {
                        accounts
                            .iter()
                            .filter_map(|id| cfg.account(id))
                            .for_each(&mut push);
                    }
                }
            }
        }
        None => cfg.accounts.iter().for_each(&mut push),
    }
    out
}

/// Quota verdict of one account for a grant.
struct QuotaVerdict {
    eligible: bool,
    /// Ineligible because a quota window is used up (a rate limit, not a
    /// sign-in or validation problem).
    exhausted: bool,
    remaining_pct: f64,
    /// When capacity returns, if exhausted and known.
    available_at: Option<DateTime<Utc>>,
}

/// When every exhausted bucket in `keys` has reset (`None` if any is unknown).
fn exhausted_until(
    q: &AccountQuota,
    keys: &[pill_router_core::quota::BucketKey],
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let mut until: Option<DateTime<Utc>> = None;
    for k in keys {
        let Some(b) = q.bucket(k) else { continue };
        if b.exhausted_at(now) {
            let r = b.resets_at.filter(|r| *r > now)?;
            until = Some(until.map_or(r, |u| u.max(r)));
        }
    }
    until
}

fn model_verdict(q: &AccountQuota, model: &str, now: DateTime<Utc>) -> QuotaVerdict {
    let e: Eligibility = q.eligibility(model, now);
    let exhausted = !e.eligible
        && !q.needs_signin
        && !q.validation_required
        && e.reason
            .as_deref()
            .is_some_and(|r| r.starts_with("EXHAUSTED"));
    QuotaVerdict {
        eligible: e.eligible,
        exhausted,
        remaining_pct: e.remaining_pct,
        available_at: exhausted
            .then(|| exhausted_until(q, &e.buckets, now))
            .flatten(),
    }
}

/// Model-independent verdict: eligible while any metered family (bucket
/// scope) still has every one of its windows open.
fn overall_verdict(q: &AccountQuota, now: DateTime<Utc>) -> QuotaVerdict {
    if q.needs_signin || q.validation_required {
        return QuotaVerdict {
            eligible: false,
            exhausted: false,
            remaining_pct: 0.0,
            available_at: None,
        };
    }
    if q.buckets.is_empty() {
        return QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: 100.0,
            available_at: None,
        };
    }
    let mut scopes: Vec<Option<String>> = Vec::new();
    for b in &q.buckets {
        if !scopes.contains(&b.key.scope) {
            scopes.push(b.key.scope.clone());
        }
    }
    let mut best: Option<f64> = None;
    let mut soonest: Option<DateTime<Utc>> = None;
    let mut any_exhausted = false;
    let mut unknown_reset = false;
    for scope in scopes {
        let keys: Vec<_> = q
            .buckets
            .iter()
            .filter(|b| b.key.scope == scope)
            .map(|b| b.key.clone())
            .collect();
        let group: Vec<_> = q.buckets.iter().filter(|b| b.key.scope == scope).collect();
        if group.iter().any(|b| !b.eligible) {
            continue;
        }
        if group.iter().any(|b| b.exhausted_at(now)) {
            any_exhausted = true;
            match exhausted_until(q, &keys, now) {
                Some(t) => soonest = Some(soonest.map_or(t, |s| s.min(t))),
                None => unknown_reset = true,
            }
            continue;
        }
        let rem = group
            .iter()
            .map(|b| b.remaining_at(now))
            .fold(100.0_f64, f64::min);
        best = Some(best.map_or(rem, |b| b.max(rem)));
    }
    match best {
        Some(rem) => QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: rem,
            available_at: None,
        },
        None => QuotaVerdict {
            eligible: false,
            exhausted: any_exhausted,
            remaining_pct: 0.0,
            available_at: if unknown_reset { None } else { soonest },
        },
    }
}

fn verdict(
    pool: &ModelPoolRouter,
    id: &str,
    model: Option<&str>,
    now: DateTime<Utc>,
) -> QuotaVerdict {
    match pool.quotas().get(id) {
        Some(q) => match model {
            Some(m) => model_verdict(&q, m, now),
            None => overall_verdict(&q, now),
        },
        None => QuotaVerdict {
            eligible: true,
            exhausted: false,
            remaining_pct: 100.0,
            available_at: None,
        },
    }
}

/// Whether a lock means the account is rate limited (429) rather than
/// unusable for another reason the grant broker found (503).
fn is_rate_limit_lock(lock: &QuotaLock) -> bool {
    ![
        REASON_NEEDS_SIGNIN,
        REASON_TOKEN_UNAVAILABLE,
        REASON_UNAUTHORIZED,
    ]
    .iter()
    .any(|p| lock.reason.starts_with(p))
}

fn status_blocked(db: &Database, id: &str) -> bool {
    db.get_account(id)
        .ok()
        .flatten()
        .is_some_and(|r| matches!(r.status.as_str(), "needs_signin" | "disabled"))
}

/// Candidate accounts in the order to try them.
fn candidates(
    s: &GrantState,
    cfg: &RouterConfig,
    model: Option<&str>,
    session: Option<&str>,
    excluded: &HashSet<String>,
) -> Vec<AccountConfig> {
    let mut out: Vec<AccountConfig> = Vec::new();
    let mut push = |a: AccountConfig| {
        if !excluded.contains(&a.id) && !out.iter().any(|o| o.id == a.id) {
            out.push(a);
        }
    };

    if let (Some(model), Some(_)) = (model, antigravity_route(cfg, model)) {
        let sess = session.map(session_key);
        // `NoCapacity`: every Antigravity account of the route is locked or
        // ineligible (classified afterwards).
        if let Ok(plan) = s.pool.plan(cfg, model, sess.as_ref()) {
            for tier in &plan.tiers {
                if let PlannedTierKind::Subscription {
                    provider,
                    candidates,
                } = &tier.kind
                {
                    if *provider != AG {
                        continue;
                    }
                    for c in candidates {
                        // A sticky account inside a short lock: a grant cannot
                        // wait, so it is not handed out.
                        if c.wait_ms.is_some_and(|w| w > 0) {
                            continue;
                        }
                        if let Some(a) = is_antigravity(cfg, &c.account_id) {
                            push(a);
                        }
                    }
                }
            }
        }
        return out;
    }

    let now = s.pool.now();
    let mut scored: Vec<(AccountConfig, f64, usize)> = Vec::new();
    for (order, a) in scope_accounts(cfg, None).into_iter().enumerate() {
        if excluded.contains(&a.id) || status_blocked(&s.db, &a.id) {
            continue;
        }
        if s.pool.locks().get(&account_key(&a.id), now).is_some() {
            continue;
        }
        let v = verdict(&s.pool, &a.id, model, now);
        if !v.eligible {
            continue;
        }
        scored.push((a, v.remaining_pct, order));
    }
    scored.sort_by(|(a, ra, oa), (b, rb, ob)| {
        rb.partial_cmp(ra)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.priority.cmp(&b.priority))
            .then(oa.cmp(ob))
    });
    if let Some(sess) = session {
        let aff = affinity_model(cfg, model);
        let ttl = Duration::seconds(cfg.affinity.session_ttl_secs as i64);
        if let Some(target) = s.pool.affinity().get(&aff, sess, now, ttl) {
            match scored
                .iter()
                .position(|(a, _, _)| account_key(&a.id) == target)
            {
                Some(pos) => {
                    let lead = scored.remove(pos);
                    scored.insert(0, lead);
                }
                None => s.pool.affinity().unbind(&aff, sess),
            }
        }
    }
    for (a, _, _) in scored {
        push(a);
    }
    out
}

/// Non-secret fields of the account home's `acp_token.json`.
struct TokenFileMeta {
    token_uri: Option<String>,
    scopes: Option<Vec<String>>,
    project_id: Option<String>,
}

fn token_file_meta(s: &GrantState, account_id: &str) -> TokenFileMeta {
    let path = account_home(s.harness.data_dir(), AG, account_id).join(ANTIGRAVITY_TOKEN_FILE);
    let v: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let str_field = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let scopes = match v.get("scopes") {
        Some(Value::Array(a)) => Some(
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>(),
        ),
        Some(Value::String(s)) => Some(s.split_whitespace().map(str::to_string).collect()),
        _ => None,
    }
    .filter(|v| !v.is_empty());
    TokenFileMeta {
        token_uri: str_field("token_uri"),
        scopes,
        project_id: str_field("project_id"),
    }
}

/// Seconds until `t` for `Retry-After` (at least 1).
fn retry_after_secs(t: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    let ms = (t - now).num_milliseconds().max(0);
    ((ms + 999) / 1000).max(1)
}

/// `POST /v1/grants/antigravity`.
async fn grant(
    State(s): State<GrantState>,
    caller: Option<Extension<CallerIdentity>>,
    body: Bytes,
) -> Response {
    if let Some(msg) = crate::guard::subscription_refusal(&s.auth) {
        return json_error(StatusCode::FORBIDDEN, "permission_error", &msg);
    }
    let req: GrantRequest = match parse_object(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let model = non_empty(req.model);
    let session = non_empty(req.session);
    let caller = caller.map(|Extension(c)| c).unwrap_or_default();
    if let Some(m) = model.as_deref() {
        if !caller.allows(m) {
            return json_error(
                StatusCode::FORBIDDEN,
                "model_not_allowed",
                &format!("model `{m}` is not allowed for this API key"),
            );
        }
    }
    let excluded: HashSet<String> = req
        .exclude_accounts
        .into_iter()
        .map(|a| a.trim().to_string())
        .filter(|a| !a.is_empty())
        .collect();

    let cfg = s.config.current();
    let tried = candidates(&s, &cfg, model.as_deref(), session.as_deref(), &excluded);

    for acct in &tried {
        let key = account_key(&acct.id);
        let cred = match s.harness.antigravity_token(&acct.id).await {
            Ok(Some(c)) => c,
            Ok(None) => continue,
            Err(AcpError::NeedsSignin { .. }) => {
                tracing::warn!(account = %acct.id, "Antigravity grant: account needs sign-in");
                s.pool
                    .observe_rejection(&key, LockKind::Hard, None, None, REASON_NEEDS_SIGNIN);
                continue;
            }
            Err(e) => {
                tracing::warn!(account = %acct.id, error = %e, "Antigravity grant: token unavailable");
                continue;
            }
        };
        if cred.access_token.expose().is_empty() {
            continue;
        }
        // No known expiry: renew once so the grant carries a real one.
        let cred = if cred.expires_at.is_none() {
            let current = cred.access_token.expose().to_string();
            match s
                .harness
                .antigravity_token_rejected(&acct.id, &current)
                .await
            {
                Ok(Some(c)) => c,
                Ok(None) => continue,
                Err(AcpError::NeedsSignin { .. }) => {
                    s.pool
                        .observe_rejection(&key, LockKind::Hard, None, None, REASON_NEEDS_SIGNIN);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(account = %acct.id, error = %e, "Antigravity grant: token unavailable");
                    continue;
                }
            }
        } else {
            cred
        };
        let access = cred.access_token.expose();
        let fresh_until = Utc::now() + Duration::seconds(MIN_GRANT_VALIDITY_SECS);
        let expires_at = match cred.expires_at {
            Some(t) if !access.is_empty() && t > fresh_until => t,
            _ => {
                // Renewal failed softly (network, token endpoint, no client):
                // never hand out a token that is about to expire.
                tracing::warn!(account = %acct.id, "Antigravity grant: no fresh access token; trying the next account");
                s.pool.observe_rejection(
                    &key,
                    LockKind::Transient,
                    Some(Duration::seconds(TOKEN_UNAVAILABLE_LOCK_SECS)),
                    None,
                    REASON_TOKEN_UNAVAILABLE,
                );
                continue;
            }
        };

        if let Some(sess) = session.as_deref() {
            let aff = affinity_model(&cfg, model.as_deref());
            s.pool.bind(&aff, &session_key(sess), &key);
        }
        let meta = token_file_meta(&s, &acct.id);
        let mut out = Map::new();
        out.insert("account_id".into(), json!(acct.id));
        let label = if acct.label.trim().is_empty() {
            acct.id.clone()
        } else {
            acct.label.clone()
        };
        out.insert("account_label".into(), json!(label));
        let plan_tier = Some(acct.plan_tier.trim().to_string())
            .filter(|p| !p.is_empty())
            .or_else(|| cred.plan_tier.clone().filter(|p| !p.trim().is_empty()));
        if let Some(p) = plan_tier {
            out.insert("plan_tier".into(), json!(p));
        }
        out.insert("access_token".into(), json!(access));
        out.insert("token_type".into(), json!("Bearer"));
        out.insert(
            "expires_at".into(),
            json!(expires_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        );
        out.insert("expires_at_ms".into(), json!(expires_at.timestamp_millis()));
        out.insert(
            "token_uri".into(),
            json!(meta.token_uri.as_deref().unwrap_or(DEFAULT_TOKEN_URI)),
        );
        if let Some(scopes) = cred
            .scopes
            .clone()
            .filter(|v| !v.is_empty())
            .or(meta.scopes)
        {
            out.insert("scopes".into(), json!(scopes));
        }
        if let Some(p) = meta.project_id {
            out.insert("project_id".into(), json!(p));
        }
        tracing::info!(account = %acct.id, "granted an Antigravity access token");
        return no_store((StatusCode::OK, axum::Json(Value::Object(out))).into_response());
    }

    // Nothing granted: rate limited (429) or no usable account (503).
    let now = s.pool.now();
    let scope: Vec<AccountConfig> = scope_accounts(&cfg, model.as_deref())
        .into_iter()
        .filter(|a| !excluded.contains(&a.id))
        .collect();
    let verdict_model = antigravity_route(&cfg, model.as_deref())
        .map(|r| r.model.clone())
        .or(model.clone());
    let mut limited = false;
    let mut soonest: Option<DateTime<Utc>> = None;
    for a in &scope {
        let mut until = None;
        if let Some(lock) = s.pool.locks().get(&account_key(&a.id), now) {
            if !is_rate_limit_lock(&lock) {
                continue;
            }
            limited = true;
            until = Some(lock.until);
        } else {
            let v = verdict(&s.pool, &a.id, verdict_model.as_deref(), now);
            if v.exhausted {
                limited = true;
                until = v.available_at;
            }
        }
        if let Some(t) = until {
            soonest = Some(soonest.map_or(t, |x| x.min(t)));
        }
    }
    if limited {
        let mut r = json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "every eligible Antigravity account is rate limited or out of quota",
        );
        if let Some(t) = soonest {
            if let Ok(v) = HeaderValue::from_str(&retry_after_secs(t, now).to_string()) {
                r.headers_mut().insert(header::RETRY_AFTER, v);
            }
        }
        return r;
    }
    let msg = if scope.is_empty() {
        "no enabled Antigravity account is configured for this request"
    } else {
        "no Antigravity account could provide a fresh access token"
    };
    json_error(StatusCode::SERVICE_UNAVAILABLE, "no_eligible_account", msg)
}

/// `POST /v1/grants/antigravity/feedback`.
async fn feedback(State(s): State<GrantState>, body: Bytes) -> Response {
    if let Some(msg) = crate::guard::subscription_refusal(&s.auth) {
        return json_error(StatusCode::FORBIDDEN, "permission_error", &msg);
    }
    let req: FeedbackRequest = match parse_object(&body) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let Some(account_id) = non_empty(req.account_id) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`account_id` is required",
        );
    };
    let outcome = non_empty(req.outcome).unwrap_or_default();
    if !matches!(outcome.as_str(), "rate_limited" | "unauthorized" | "ok") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`outcome` must be one of `rate_limited`, `unauthorized`, `ok`",
        );
    }
    let cfg = s.config.current();
    if is_antigravity(&cfg, &account_id).is_none() {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "unknown Antigravity account",
        );
    }
    let key = account_key(&account_id);
    let model = non_empty(req.model);
    let session = non_empty(req.session);
    let aff = affinity_model(&cfg, model.as_deref());
    let ttl = Duration::seconds(cfg.affinity.session_ttl_secs as i64);
    // Drop the session's binding when it points at this account.
    let unbind = || {
        if let Some(sess) = session.as_deref() {
            if s.pool
                .affinity()
                .peek(&aff, sess, s.pool.now(), ttl)
                .as_deref()
                == Some(&key)
            {
                s.pool.affinity().unbind(&aff, sess);
            }
        }
    };
    let detail = non_empty(req.reason)
        .map(|r| r.chars().take(200).collect::<String>())
        .unwrap_or_default();
    let reason = |prefix: &str| {
        if detail.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix}: {detail}")
        }
    };

    match outcome.as_str() {
        "rate_limited" => {
            let secs = req
                .retry_after_secs
                .unwrap_or(DEFAULT_RATE_LIMIT_SECS)
                .clamp(1, MAX_RATE_LIMIT_SECS);
            s.pool.observe_rejection(
                &key,
                LockKind::Transient,
                Some(Duration::seconds(secs as i64)),
                None,
                &reason(REASON_RATE_LIMITED),
            );
            unbind();
            tracing::info!(account = %account_id, retry_after_secs = secs, "Antigravity grant reported rate limited");
        }
        "unauthorized" => {
            let rejected = non_empty(req.access_token);
            let renewed = match rejected.as_deref() {
                Some(tok) => match s.harness.antigravity_token_rejected(&account_id, tok).await {
                    Ok(Some(c)) => {
                        let fresh_until = Utc::now() + Duration::seconds(MIN_GRANT_VALIDITY_SECS);
                        let fresh = c.access_token.expose() != tok
                            && !c.access_token.expose().is_empty()
                            && c.expires_at.is_some_and(|t| t > fresh_until);
                        if fresh {
                            Ok(())
                        } else {
                            Err(LockKind::Transient)
                        }
                    }
                    Ok(None) => Err(LockKind::Transient),
                    Err(AcpError::NeedsSignin { .. }) => Err(LockKind::Hard),
                    Err(e) => {
                        tracing::warn!(account = %account_id, error = %e, "Antigravity grant: renewal after rejection failed");
                        Err(LockKind::Transient)
                    }
                },
                None => Err(LockKind::Transient),
            };
            match renewed {
                Ok(()) => {
                    tracing::info!(account = %account_id, "renewed a rejected Antigravity grant token");
                }
                Err(LockKind::Hard) => {
                    s.pool.observe_rejection(
                        &key,
                        LockKind::Hard,
                        None,
                        None,
                        &reason(REASON_NEEDS_SIGNIN),
                    );
                    unbind();
                }
                Err(LockKind::Transient) => {
                    s.pool.observe_rejection(
                        &key,
                        LockKind::Transient,
                        Some(Duration::seconds(TOKEN_UNAVAILABLE_LOCK_SECS)),
                        None,
                        &reason(REASON_UNAUTHORIZED),
                    );
                    unbind();
                }
            }
        }
        _ => {
            // Healthy: keep the session's binding warm.
            if let Some(sess) = session.as_deref() {
                if s.pool
                    .affinity()
                    .peek(&aff, sess, s.pool.now(), ttl)
                    .as_deref()
                    == Some(&key)
                {
                    s.pool.bind(&aff, &session_key(sess), &key);
                }
            }
        }
    }
    let locked = s.pool.locks().get(&key, s.pool.now()).is_some();
    (
        StatusCode::OK,
        axum::Json(json!({"ok": true, "account_id": account_id, "locked": locked})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::quota::{BucketKey, BucketKind, QuotaBucket};

    fn quota(buckets: Vec<QuotaBucket>) -> AccountQuota {
        let mut q = AccountQuota::new("ag", AG, Utc::now());
        q.buckets = buckets;
        q
    }

    #[test]
    fn overall_verdict_is_eligible_while_any_family_has_room() {
        let now = Utc::now();
        let reset = now + Duration::hours(2);
        let q = quota(vec![
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                100.0,
                Some(reset),
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "claude"),
                40.0,
                Some(reset),
            ),
        ]);
        let v = overall_verdict(&q, now);
        assert!(v.eligible);
        assert!((v.remaining_pct - 60.0).abs() < 1e-6);
    }

    #[test]
    fn overall_verdict_reports_the_soonest_family_reset_when_exhausted() {
        let now = Utc::now();
        let soon = now + Duration::minutes(30);
        let late = now + Duration::hours(5);
        let q = quota(vec![
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "gemini"),
                100.0,
                Some(late),
            ),
            QuotaBucket::new(
                BucketKey::scoped(BucketKind::FamilyFiveHour, "claude"),
                100.0,
                Some(soon),
            ),
        ]);
        let v = overall_verdict(&q, now);
        assert!(!v.eligible);
        assert!(v.exhausted);
        assert_eq!(v.available_at, Some(soon));
    }

    #[test]
    fn needs_signin_is_not_a_rate_limit() {
        let mut q = quota(Vec::new());
        q.needs_signin = true;
        let v = overall_verdict(&q, Utc::now());
        assert!(!v.eligible);
        assert!(!v.exhausted);
    }

    #[test]
    fn broker_lock_reasons_are_not_rate_limits() {
        let now = Utc::now();
        let lock = |reason: &str| QuotaLock {
            kind: LockKind::Transient,
            rejected_at: now,
            until: now + Duration::seconds(60),
            reason: reason.into(),
        };
        assert!(!is_rate_limit_lock(&lock(REASON_NEEDS_SIGNIN)));
        assert!(!is_rate_limit_lock(&lock(REASON_TOKEN_UNAVAILABLE)));
        assert!(!is_rate_limit_lock(&lock(&format!(
            "{REASON_UNAUTHORIZED}: x"
        ))));
        assert!(is_rate_limit_lock(&lock(&format!(
            "{REASON_RATE_LIMITED}: quota"
        ))));
        assert!(is_rate_limit_lock(&lock("upstream 429")));
    }

    #[test]
    fn retry_after_rounds_up_to_whole_seconds() {
        let now = Utc::now();
        assert_eq!(retry_after_secs(now + Duration::milliseconds(1500), now), 2);
        assert_eq!(retry_after_secs(now - Duration::seconds(5), now), 1);
    }
}
