//! Three independent, optional auth gates.
//!
//! - Data plane (`/v1/*`, `/acp*`): open, or data-plane API keys (`Authorization:
//!   Bearer`, `x-api-key`, `x-goog-api-key`) with per-key model allowlist, rate
//!   limit, monthly USD cap and expiry.
//! - Web portal (`/api/*`): open, or Argon2id password + signed HTTP-only
//!   SameSite=Lax session cookie.
//! - MCP (`/mcp`): open, or bearer tokens scoped `read_only` / `admin`
//!   (optionally accepting data-plane keys as `read_only`, within the same
//!   rate limit and monthly cap as on the data plane).
//!
//! Each gate reads only its own toggle from the live config, so turning one on
//! or off never affects the other two.

use argon2::Argon2;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use rand::RngCore;
use serde_json::json;
use sha2::Sha256;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use pill_router_core::config::{ApiAuthMode, McpAuthMode, PortalAuthMode};
use pill_router_core::storage::{ApiKeyRecord, McpScope};
use pill_router_core::{
    CallerIdentity, CallerPolicy, ConfigStore, Database, SecretString, SharedClock, Vault,
};
use pill_router_mcp::McpCaller;

pub const SESSION_COOKIE: &str = "pr_session";

/// Shared state for all three gates.
#[derive(Clone)]
pub struct AuthState {
    pub config: ConfigStore,
    pub db: Database,
    pub vault: Arc<Vault>,
    pub clock: SharedClock,
    inner: Arc<AuthInner>,
}

struct AuthInner {
    session_key: Mutex<Option<SecretString>>,
    revoked: Mutex<HashSet<String>>,
    rate: Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>,
    /// Failed sign-ins per client IP (plus a global ceiling).
    login_failures: Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>,
    /// The address actually bound (the CLI can override `server.bind`).
    effective_bind: Mutex<Option<String>>,
}

/// Failed sign-ins tolerated per client IP per 5 minutes.
pub const LOGIN_FAILURES_PER_IP: usize = 10;
/// Failed sign-ins tolerated across all clients per 5 minutes.
pub const LOGIN_FAILURES_GLOBAL: usize = 200;

fn json_error(status: StatusCode, kind: &str, message: &str) -> Response {
    let mut r = (
        status,
        axum::Json(json!({"error": {"type": kind, "message": message}})),
    )
        .into_response();
    // Named to the feedback rejection log (never sent).
    r.extensions_mut().insert(crate::grants::Rejection {
        kind: kind.to_string(),
        message: message.to_string(),
    });
    r
}

/// [`json_error`] naming the refused key's id to the feedback rejection log.
fn key_error(key_id: &str, status: StatusCode, kind: &str, message: &str) -> Response {
    let mut r = json_error(status, kind, message);
    r.extensions_mut()
        .insert(crate::grants::RejectedKey(key_id.to_string()));
    r
}

/// The answer when the database could not look up a presented API key or MCP
/// token: it may well be valid, so never a 401.
fn lookup_failed(message: &str) -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "api_error", message)
}

/// Why an API key's own terms refuse a request ([`AuthState::check_key`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyRefusal {
    Expired,
    OverCap,
    RateLimited,
}

impl KeyRefusal {
    fn message(self) -> &'static str {
        match self {
            Self::Expired => "API key expired",
            Self::OverCap => "API key monthly USD cap reached",
            Self::RateLimited => "API key rate limit",
        }
    }

    /// The HTTP answer for the refused key `key_id`.
    fn answer(self, key_id: &str) -> Response {
        let (status, kind) = match self {
            Self::Expired => (StatusCode::UNAUTHORIZED, "authentication_error"),
            Self::OverCap => (StatusCode::TOO_MANY_REQUESTS, "budget_exceeded"),
            Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error"),
        };
        key_error(key_id, status, kind, self.message())
    }
}

/// Pull a presented credential from the usual headers.
pub fn presented_token(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let v = v.trim();
        if let Some(rest) = v
            .strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
        {
            return Some(rest.trim().to_string());
        }
    }
    for h in ["x-api-key", "x-goog-api-key"] {
        if let Some(v) = headers.get(h).and_then(|v| v.to_str().ok())
            && !v.trim().is_empty()
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn private_flag(headers: &HeaderMap) -> bool {
    headers
        .get("x-pill-private")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"))
}

pub fn hash_password(password: &str) -> anyhow::Result<String> {
    if password.len() < 8 {
        anyhow::bail!("password must be at least 8 characters");
    }
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("hash failed: {e}"))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
        .unwrap_or(false)
}

impl AuthState {
    pub fn new(config: ConfigStore, db: Database, vault: Arc<Vault>, clock: SharedClock) -> Self {
        Self {
            config,
            db,
            vault,
            clock,
            inner: Arc::new(AuthInner {
                session_key: Mutex::new(None),
                revoked: Mutex::new(HashSet::new()),
                rate: Mutex::new(HashMap::new()),
                login_failures: Mutex::new(HashMap::new()),
                effective_bind: Mutex::new(None),
            }),
        }
    }

    fn session_key(&self) -> anyhow::Result<SecretString> {
        let mut g = self.inner.session_key.lock();
        if let Some(k) = g.as_ref() {
            return Ok(k.clone());
        }
        let k = self.db.portal_session_secret(&self.vault)?;
        *g = Some(k.clone());
        Ok(k)
    }

    fn sign(&self, payload: &str) -> anyhow::Result<String> {
        let key = self.session_key()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key.expose().as_bytes())
            .map_err(|e| anyhow::anyhow!("hmac: {e}"))?;
        mac.update(payload.as_bytes());
        Ok(hex::encode(mac.finalize().into_bytes()))
    }

    /// Record the address actually bound (CLI `--bind` may override config).
    pub fn set_effective_bind(&self, bind: &str) {
        *self.inner.effective_bind.lock() = Some(bind.to_string());
    }

    /// Whether the server listens on loopback only.
    pub fn binds_loopback(&self) -> bool {
        let bind = self
            .inner
            .effective_bind
            .lock()
            .clone()
            .unwrap_or_else(|| self.config.current().server.bind.clone());
        pill_router_core::config::is_loopback_bind(&bind)
    }

    /// Issue a signed session token `<epoch>.<expiry>.<nonce>.<mac>`. The
    /// persistent session epoch is bumped on password change and logout-all,
    /// which invalidates every older token (also across restarts).
    pub fn issue_session(&self) -> anyhow::Result<(String, DateTime<Utc>)> {
        let hours = self.config.current().auth.portal_session_hours;
        let hours = if hours == 0 { 24 * 7 } else { hours };
        let expires = self.clock.now() + Duration::hours(hours as i64);
        let mut nonce = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let epoch = self.db.portal_session_epoch()?;
        let payload = format!("{epoch}.{}.{}", expires.timestamp(), hex::encode(nonce));
        let mac = self.sign(&payload)?;
        Ok((format!("{payload}.{mac}"), expires))
    }

    /// Invalidate every outstanding portal session.
    pub fn logout_all(&self) -> anyhow::Result<i64> {
        let e = self.db.bump_portal_session_epoch()?;
        self.inner.revoked.lock().clear();
        Ok(e)
    }

    /// Verify a session token: signature (constant-time), epoch, expiry, revocation.
    pub fn verify_session(&self, token: &str) -> bool {
        let mut parts = token.rsplitn(2, '.');
        let (Some(mac_hex), Some(payload)) = (parts.next(), parts.next()) else {
            return false;
        };
        let Ok(key) = self.session_key() else {
            return false;
        };
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(key.expose().as_bytes()) else {
            return false;
        };
        mac.update(payload.as_bytes());
        let Ok(given) = hex::decode(mac_hex) else {
            return false;
        };
        if mac.verify_slice(&given).is_err() {
            return false;
        }
        let mut fields = payload.splitn(3, '.');
        let (Some(epoch), Some(exp), Some(nonce)) = (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        let (Ok(epoch), Ok(exp)) = (epoch.parse::<i64>(), exp.parse::<i64>()) else {
            return false;
        };
        match self.db.portal_session_epoch() {
            Ok(current) if current == epoch => {}
            _ => return false,
        }
        if self.clock.now().timestamp() >= exp {
            return false;
        }
        !self.inner.revoked.lock().contains(nonce)
    }

    pub fn revoke_session(&self, token: &str) {
        if let Some(nonce) = token.split('.').nth(2) {
            self.inner.revoked.lock().insert(nonce.to_string());
        }
    }

    fn prune_failures(&self, now: DateTime<Utc>) {
        let mut g = self.inner.login_failures.lock();
        g.retain(|_, q| {
            while q.front().is_some_and(|t| now - *t > Duration::minutes(5)) {
                q.pop_front();
            }
            !q.is_empty()
        });
    }

    /// Login throttle: per client IP (10 failures / 5 min) plus a global
    /// ceiling, so one attacker cannot lock everyone else out.
    pub fn login_allowed(&self, client: &str) -> bool {
        let now = self.clock.now();
        self.prune_failures(now);
        let g = self.inner.login_failures.lock();
        let total: usize = g.values().map(VecDeque::len).sum();
        let mine = g.get(client).map(VecDeque::len).unwrap_or(0);
        mine < LOGIN_FAILURES_PER_IP && total < LOGIN_FAILURES_GLOBAL
    }

    pub fn record_login_failure(&self, client: &str) {
        self.inner
            .login_failures
            .lock()
            .entry(client.to_string())
            .or_default()
            .push_back(self.clock.now());
    }

    /// Fixed one-minute window per key.
    fn rate_ok(&self, key_id: &str, rpm: i64) -> bool {
        let now = self.clock.now();
        let mut g = self.inner.rate.lock();
        let q = g.entry(key_id.to_string()).or_default();
        while q.front().is_some_and(|t| now - *t >= Duration::minutes(1)) {
            q.pop_front();
        }
        if q.len() as i64 >= rpm {
            return false;
        }
        q.push_back(now);
        true
    }

    /// Whole seconds until `key_id`'s oldest request leaves the 1-minute
    /// window (at least 1): the `Retry-After` for a refused request.
    fn rate_retry_after(&self, key_id: &str) -> i64 {
        let now = self.clock.now();
        let g = self.inner.rate.lock();
        let left = g
            .get(key_id)
            .and_then(|q| q.front())
            .map_or(Duration::zero(), |t| *t + Duration::minutes(1) - now);
        let ms = left.num_milliseconds().max(0);
        ((ms + 999) / 1000).clamp(1, 60)
    }

    pub fn session_cookie(&self, token: &str, expires: DateTime<Utc>) -> HeaderValue {
        let secure = self
            .config
            .current()
            .server
            .public_url
            .as_deref()
            .is_some_and(|u| u.starts_with("https://"));
        let max_age = (expires - self.clock.now()).num_seconds().max(0);
        let v = format!(
            "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{}",
            if secure { "; Secure" } else { "" }
        );
        HeaderValue::from_str(&v).unwrap_or_else(|_| HeaderValue::from_static(""))
    }

    pub fn clear_cookie() -> HeaderValue {
        HeaderValue::from_static("pr_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
    }

    pub fn session_from_headers(headers: &HeaderMap) -> Option<String> {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|kv| kv.trim().split_once('='))
            .find(|(k, _)| *k == SESSION_COOKIE)
            .map(|(_, v)| v.to_string())
    }

    pub fn portal_authenticated(&self, headers: &HeaderMap) -> bool {
        match self.config.current().auth.portal {
            PortalAuthMode::None => true,
            PortalAuthMode::Password => {
                Self::session_from_headers(headers).is_some_and(|t| self.verify_session(&t))
            }
        }
    }
}

impl AuthState {
    /// The key's own terms, for every gate that accepts one: expiry, monthly
    /// cap, then rate limit. Passing takes one slot of the key's minute,
    /// which all gates share.
    fn check_key(&self, rec: &ApiKeyRecord) -> Result<(), KeyRefusal> {
        let now = self.clock.now();
        if rec.expired_at(now) {
            return Err(KeyRefusal::Expired);
        }
        if rec.over_cap(now) {
            return Err(KeyRefusal::OverCap);
        }
        if let Some(rpm) = rec.rate_limit_rpm.filter(|r| *r > 0)
            && !self.rate_ok(&rec.id, rpm)
        {
            return Err(KeyRefusal::RateLimited);
        }
        Ok(())
    }

    /// Shared admission check for one prompt by `caller` on `model`.
    pub fn admit(&self, caller: &CallerIdentity, model: &str) -> Result<(), String> {
        if !caller.allows(model) {
            return Err(format!("model `{model}` is not allowed for this API key"));
        }
        let Some(id) = caller.api_key_id.as_deref() else {
            return Ok(());
        };
        let rec = self
            .db
            .list_api_keys()
            .map_err(|_| "key lookup failed".to_string())?
            .into_iter()
            .find(|k| k.id == id)
            .ok_or_else(|| "API key was revoked".to_string())?;
        self.check_key(&rec).map_err(|r| r.message().to_string())
    }
}

/// Per-prompt admission for ACP sessions (WebSocket frames carry many prompts
/// over one authenticated upgrade).
impl CallerPolicy for AuthState {
    fn admit_prompt(&self, caller: &CallerIdentity, model: &str) -> Result<(), String> {
        self.admit(caller, model)
    }
}

/// Codex web search (`/v1/alpha/search`): its key limits answer `503`, never
/// `429`, which older gateways read as a lock on the turn's model.
fn is_search(req: &Request<Body>) -> bool {
    req.uri().path() == "/v1/alpha/search"
}

/// A web search refused by the presented key's own limit (`what`): `503
/// overloaded_error` with the router's text (no key, no spend), plus
/// `Retry-After` when the limit lifts on its own soon (`retry_after_s`).
fn search_key_unavailable(key_id: &str, what: &str, retry_after_s: Option<i64>) -> Response {
    let mut r = key_error(
        key_id,
        StatusCode::SERVICE_UNAVAILABLE,
        "overloaded_error",
        &format!("web search is unavailable: this API key reached its {what}; retry later"),
    );
    pill_router_proxy::engine::tag_router_503(
        &mut r,
        pill_router_proxy::engine::Router503::NoCapacity,
    );
    if let Some(s) = retry_after_s
        && let Ok(v) = HeaderValue::from_str(&s.to_string())
    {
        r.headers_mut().insert(header::RETRY_AFTER, v);
    }
    r
}

/// Data plane gate for `/v1/*` and `/acp*`.
pub async fn api_gate(
    State(auth): State<AuthState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let private = private_flag(req.headers());
    match auth.config.current().auth.api {
        ApiAuthMode::None => {
            req.extensions_mut().insert(CallerIdentity {
                api_key_id: None,
                allowed_models: Vec::new(),
                private,
            });
            next.run(req).await
        }
        ApiAuthMode::ApiKeys => {
            let Some(token) = presented_token(req.headers()) else {
                return json_error(
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "missing API key",
                );
            };
            let rec = match auth.db.verify_api_key(&token) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return json_error(
                        StatusCode::UNAUTHORIZED,
                        "authentication_error",
                        "invalid API key",
                    );
                }
                Err(_) => return lookup_failed("key lookup failed"),
            };
            if let Err(refusal) = auth.check_key(&rec) {
                return match refusal {
                    KeyRefusal::OverCap if is_search(&req) => {
                        search_key_unavailable(&rec.id, "monthly USD cap", None)
                    }
                    KeyRefusal::RateLimited if is_search(&req) => {
                        let wait = auth.rate_retry_after(&rec.id);
                        search_key_unavailable(&rec.id, "rate limit", Some(wait))
                    }
                    refusal => refusal.answer(&rec.id),
                };
            }
            req.extensions_mut().insert(CallerIdentity {
                api_key_id: Some(rec.id.clone()),
                allowed_models: rec.allowed_models.clone(),
                private,
            });
            next.run(req).await
        }
    }
}

/// Portal gate for `/api/*` (auth endpoints are mounted outside it).
pub async fn portal_gate(
    State(auth): State<AuthState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if auth.portal_authenticated(req.headers()) {
        next.run(req).await
    } else {
        json_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "sign in required",
        )
    }
}

/// MCP gate for `/mcp`. Always inserts an [`McpCaller`]; the MCP server fails
/// closed (read-only) if it is ever absent.
pub async fn mcp_gate(
    State(auth): State<AuthState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let cfg = auth.config.current();
    let scope = match cfg.auth.mcp {
        // `mcp = none` must not be a way around `portal = password`: open MCP
        // is read-only then, unless the operator explicitly opts into admin.
        McpAuthMode::None
            if cfg.auth.portal == PortalAuthMode::Password && !cfg.auth.mcp_open_admin =>
        {
            McpScope::ReadOnly
        }
        McpAuthMode::None => McpScope::Admin,
        McpAuthMode::BearerTokens => {
            let Some(token) = presented_token(req.headers()) else {
                return mcp_unauthorized("missing bearer token");
            };
            match auth.db.verify_mcp_token(&token) {
                Ok(Some(t)) if !t.expires_at.is_some_and(|e| auth.clock.now() >= e) => t.scope,
                Ok(_) => {
                    let key = if cfg.auth.mcp_accept_api_keys {
                        match auth.db.verify_api_key(&token) {
                            Ok(key) => key,
                            Err(_) => return lookup_failed("key lookup failed"),
                        }
                    } else {
                        None
                    };
                    // Only unrestricted keys: control-plane read tools would
                    // otherwise reveal models a restricted key may not use.
                    let Some(key) = key.filter(|k| k.allowed_models.is_empty()) else {
                        return mcp_unauthorized("invalid token");
                    };
                    match auth.check_key(&key) {
                        Ok(()) => McpScope::ReadOnly,
                        Err(KeyRefusal::Expired) => return mcp_unauthorized("invalid token"),
                        Err(refusal) => return refusal.answer(&key.id),
                    }
                }
                Err(_) => return lookup_failed("token lookup failed"),
            }
        }
    };
    req.extensions_mut().insert(McpCaller { scope });
    next.run(req).await
}

fn mcp_unauthorized(msg: &str) -> Response {
    let mut r = json_error(StatusCode::UNAUTHORIZED, "authentication_error", msg);
    r.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_core::{MasterKey, RouterConfig, system_clock};

    fn state() -> AuthState {
        AuthState::new(
            ConfigStore::new(RouterConfig::default(), None).unwrap(),
            Database::open_in_memory().unwrap(),
            Arc::new(Vault::new(MasterKey::generate())),
            system_clock(),
        )
    }

    #[test]
    fn argon2_roundtrip() {
        let h = hash_password("correct horse").unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password("correct horse", &h));
        assert!(!verify_password("wrong horse!", &h));
        assert!(hash_password("short").is_err());
    }

    #[test]
    fn session_sign_verify_revoke_tamper() {
        let s = state();
        let (tok, _) = s.issue_session().unwrap();
        assert!(s.verify_session(&tok));
        let mut tampered = tok.clone();
        tampered.replace_range(0..1, "9");
        assert!(!s.verify_session(&tampered));
        s.revoke_session(&tok);
        assert!(!s.verify_session(&tok));
        assert!(!s.verify_session("garbage"));
    }

    #[test]
    fn epoch_bump_invalidates_every_session_across_restarts() {
        let s = state();
        let (a, _) = s.issue_session().unwrap();
        let (b, _) = s.issue_session().unwrap();
        assert!(s.verify_session(&a) && s.verify_session(&b));
        s.logout_all().unwrap();
        assert!(!s.verify_session(&a) && !s.verify_session(&b));
        // A "restart" (fresh in-memory revocation list, same db) keeps them dead.
        let restarted = AuthState::new(
            s.config.clone(),
            s.db.clone(),
            s.vault.clone(),
            s.clock.clone(),
        );
        assert!(!restarted.verify_session(&a));
        let (c, _) = restarted.issue_session().unwrap();
        assert!(restarted.verify_session(&c));
    }

    #[test]
    fn login_throttle_is_per_ip() {
        let s = state();
        for _ in 0..LOGIN_FAILURES_PER_IP {
            assert!(s.login_allowed("10.0.0.1"));
            s.record_login_failure("10.0.0.1");
        }
        assert!(!s.login_allowed("10.0.0.1"));
        assert!(
            s.login_allowed("10.0.0.2"),
            "other clients are not locked out"
        );
    }

    #[test]
    fn caller_policy_checks_allowlist() {
        let s = state();
        let c = CallerIdentity {
            allowed_models: vec!["a".into()],
            ..Default::default()
        };
        assert!(s.admit_prompt(&c, "a").is_ok());
        assert!(s.admit_prompt(&c, "b").is_err());
        let ghost = CallerIdentity {
            api_key_id: Some("key_missing".into()),
            ..Default::default()
        };
        assert!(s.admit_prompt(&ghost, "a").is_err());
    }

    #[test]
    fn token_extraction() {
        let mut h = HeaderMap::new();
        h.insert("x-api-key", HeaderValue::from_static("k1"));
        assert_eq!(presented_token(&h).as_deref(), Some("k1"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer k2"));
        assert_eq!(presented_token(&h).as_deref(), Some("k2"));
    }
}
