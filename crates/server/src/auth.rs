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
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::Semaphore;

use pill_router_core::config::{ApiAuthMode, McpAuthMode, PortalAuthMode};
use pill_router_core::storage::{ApiKeyRecord, McpScope};
use pill_router_core::{
    CallerIdentity, CallerPolicy, ConfigStore, CoreResult, Database, SecretString, SharedClock,
    Vault,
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
    /// Locked before the database, never the other way round.
    signed_out: Mutex<SignedOut>,
    rate: Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>,
    /// Failed sign-ins per client IP (plus a global ceiling).
    login_failures: Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>,
    /// The address actually bound (the CLI can override `server.bind`).
    effective_bind: Mutex<Option<String>>,
    /// Caps the password hashes running at once ([`AuthState::hash_off_thread`]).
    hashing: Arc<Semaphore>,
}

/// Sessions signed out before their expiry: the stored rows, plus any whose
/// row could not be written.
#[derive(Default)]
struct SignedOut {
    /// Digest of the session id to the session's expiry (Unix seconds).
    ids: HashMap<String, i64>,
    /// The stored sign-out counter `ids` is current with.
    rev: i64,
}

impl SignedOut {
    /// Add every stored row. Entries whose row could not be written stay.
    fn load(&mut self, db: &Database, now: DateTime<Utc>) -> CoreResult<()> {
        let (rows, rev) = db.portal_signed_out()?;
        self.ids.extend(rows);
        self.rev = rev;
        self.prune(now);
        Ok(())
    }

    fn prune(&mut self, now: DateTime<Utc>) {
        self.ids.retain(|_, expires| *expires > now.timestamp());
    }
}

/// A session token whose signature is ours and whose time is not up.
struct SignedSession {
    epoch: i64,
    expires: DateTime<Utc>,
    /// SHA-256 hex of the token's random id.
    id_hash: String,
}

/// A sign-in attempt counted as failed until [`AuthState::login_succeeded`]
/// takes it back, so attempts still being checked count too.
#[must_use]
#[derive(Debug)]
pub struct LoginAttempt {
    client: String,
    at: DateTime<Utc>,
}

/// Failed sign-ins tolerated per client IP per 5 minutes.
pub const LOGIN_FAILURES_PER_IP: usize = 10;
/// Failed sign-ins tolerated across all clients per 5 minutes.
pub const LOGIN_FAILURES_GLOBAL: usize = 200;
/// Password hashes computed at once; further ones wait their turn.
pub const PASSWORD_HASHES_AT_ONCE: usize = 2;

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
    /// Fails when the stored sign-outs cannot be read: without them a session
    /// that was signed out would be let in again.
    pub fn new(
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
        clock: SharedClock,
    ) -> CoreResult<Self> {
        let now = clock.now();
        if let Err(e) = db.prune_portal_signed_out(now) {
            tracing::warn!(error = %e, "expired portal sign-outs could not be pruned");
        }
        let mut signed_out = SignedOut::default();
        signed_out.load(&db, now)?;
        Ok(Self {
            config,
            db,
            vault,
            clock,
            inner: Arc::new(AuthInner {
                session_key: Mutex::new(None),
                signed_out: Mutex::new(signed_out),
                rate: Mutex::new(HashMap::new()),
                login_failures: Mutex::new(HashMap::new()),
                effective_bind: Mutex::new(None),
                hashing: Arc::new(Semaphore::new(PASSWORD_HASHES_AT_ONCE)),
            }),
        })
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
        self.issue_session_for(self.db.portal_session_epoch()?)
    }

    /// [`Self::issue_session`] for the epoch read before the password was
    /// checked: if the password changed meanwhile, the session is already over.
    pub fn issue_session_for(&self, epoch: i64) -> anyhow::Result<(String, DateTime<Utc>)> {
        let hours = self.config.current().auth.portal_session_hours;
        let hours = if hours == 0 { 24 * 7 } else { hours };
        let expires = self.clock.now() + Duration::hours(hours as i64);
        let mut nonce = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let payload = format!("{epoch}.{}.{}", expires.timestamp(), hex::encode(nonce));
        let mac = self.sign(&payload)?;
        Ok((format!("{payload}.{mac}"), expires))
    }

    /// Invalidate every outstanding portal session.
    pub fn logout_all(&self) -> CoreResult<i64> {
        self.end_sessions(Database::bump_portal_session_epoch)
    }

    /// Store a new portal password hash and invalidate every outstanding
    /// portal session with it.
    pub fn set_portal_password_hash(&self, hash: &str) -> CoreResult<i64> {
        self.end_sessions(|db| db.set_portal_password_and_bump_epoch(hash))
    }

    /// Run `bump`, which ends every session of the current epoch, and drop
    /// the sign-outs it makes redundant.
    fn end_sessions(&self, bump: impl FnOnce(&Database) -> CoreResult<i64>) -> CoreResult<i64> {
        // Held across the write: a session of the new epoch signed out right
        // after it must not be dropped too.
        let mut signed_out = self.inner.signed_out.lock();
        let epoch = bump(&self.db)?;
        signed_out.ids.clear();
        Ok(epoch)
    }

    /// Read a session token: `None` unless its signature (compared in
    /// constant time) is ours and it has not expired. The caller still
    /// checks the epoch and the sign-outs.
    fn read_session(&self, token: &str) -> anyhow::Result<Option<SignedSession>> {
        let key = self.session_key()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key.expose().as_bytes())
            .map_err(|e| anyhow::anyhow!("hmac: {e}"))?;
        Ok((|| {
            let (payload, mac_hex) = token.rsplit_once('.')?;
            mac.update(payload.as_bytes());
            mac.verify_slice(&hex::decode(mac_hex).ok()?).ok()?;
            let mut fields = payload.splitn(3, '.');
            let epoch = fields.next()?.parse().ok()?;
            let expires = DateTime::from_timestamp(fields.next()?.parse().ok()?, 0)?;
            let id_hash = hex::encode(Sha256::digest(fields.next()?));
            (self.clock.now() < expires).then_some(SignedSession {
                epoch,
                expires,
                id_hash,
            })
        })())
    }

    /// Verify a session token: signature, expiry, epoch, sign-out.
    pub fn verify_session(&self, token: &str) -> bool {
        let Ok(Some(session)) = self.read_session(token) else {
            return false;
        };
        // Before the epoch is read: ending every session clears the sign-outs,
        // so an epoch read earlier could be checked against an emptied set.
        let mut signed_out = self.inner.signed_out.lock();
        let Ok(state) = self.db.portal_session_state() else {
            return false;
        };
        if state.epoch != session.epoch {
            return false;
        }
        // Another process stored a sign-out since (a hot swap's old process
        // answers its open connections until it exits).
        if state.signed_out_rev > signed_out.rev
            && signed_out.load(&self.db, self.clock.now()).is_err()
        {
            return false;
        }
        !signed_out.ids.contains_key(&session.id_hash)
    }

    /// Sign one session out until it expires. A token that is not a live
    /// session is ignored. On an error the session is still over in this
    /// process, but may not be after a restart.
    pub fn revoke_session(&self, token: &str) -> anyhow::Result<()> {
        let Some(session) = self.read_session(token)? else {
            return Ok(());
        };
        let mut signed_out = self.inner.signed_out.lock();
        let state = self.db.portal_session_state();
        if state.as_ref().is_ok_and(|s| s.epoch != session.epoch) {
            return Ok(());
        }
        let now = self.clock.now();
        signed_out.prune(now);
        let new = signed_out
            .ids
            .insert(session.id_hash.clone(), session.expires.timestamp())
            .is_none();
        state?;
        let rev = self
            .db
            .sign_out_portal_session(&session.id_hash, session.expires, now)?;
        // Any other step may hold another process's rows: the next check loads them.
        if new && rev == signed_out.rev + 1 {
            signed_out.rev = rev;
        }
        Ok(())
    }

    /// Run password hashing `work` on the blocking pool, at most
    /// [`PASSWORD_HASHES_AT_ONCE`] at a time.
    pub async fn hash_off_thread<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let permit = self.inner.hashing.clone().acquire_owned().await?;
        Ok(tokio::task::spawn_blocking(move || {
            // Held until the hash is done, even if the caller went away.
            let _permit = permit;
            work()
        })
        .await?)
    }

    /// Login throttle: per client IP (10 failures / 5 min) plus a global
    /// ceiling, so one attacker cannot lock everyone else out. `None` when
    /// throttled; otherwise the attempt already counts as a failure, so
    /// parallel attempts cannot pass the limit together.
    pub fn begin_login(&self, client: &str) -> Option<LoginAttempt> {
        let mut g = self.inner.login_failures.lock();
        let now = self.clock.now();
        g.retain(|_, q| {
            while q.front().is_some_and(|t| now - *t > Duration::minutes(5)) {
                q.pop_front();
            }
            !q.is_empty()
        });
        let total: usize = g.values().map(VecDeque::len).sum();
        let mine = g.get(client).map_or(0, VecDeque::len);
        if mine >= LOGIN_FAILURES_PER_IP || total >= LOGIN_FAILURES_GLOBAL {
            return None;
        }
        g.entry(client.to_string()).or_default().push_back(now);
        Some(LoginAttempt {
            client: client.to_string(),
            at: now,
        })
    }

    /// The attempt was no failure: stop counting it (and only it).
    pub fn login_succeeded(&self, attempt: LoginAttempt) {
        let mut g = self.inner.login_failures.lock();
        if let Some(q) = g.get_mut(&attempt.client) {
            if let Some(i) = q.iter().rposition(|t| *t == attempt.at) {
                q.remove(i);
            }
            if q.is_empty() {
                g.remove(&attempt.client);
            }
        }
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
    use pill_router_core::{ManualClock, MasterKey, RouterConfig, system_clock};

    fn state() -> AuthState {
        AuthState::new(
            ConfigStore::new(RouterConfig::default(), None).unwrap(),
            Database::open_in_memory().unwrap(),
            Arc::new(Vault::new(MasterKey::generate())),
            system_clock(),
        )
        .unwrap()
    }

    /// `s` as another process (or the next start) sees it: same database,
    /// nothing in memory.
    fn reopened(s: &AuthState) -> AuthState {
        AuthState::new(
            s.config.clone(),
            s.db.clone(),
            s.vault.clone(),
            s.clock.clone(),
        )
        .unwrap()
    }

    fn with_clock() -> (AuthState, ManualClock) {
        let clock = ManualClock::new(Utc::now());
        let s = state();
        let s = AuthState::new(s.config, s.db, s.vault, Arc::new(clock.clone())).unwrap();
        (s, clock)
    }

    fn stored(s: &AuthState) -> usize {
        s.db.portal_signed_out().unwrap().0.len()
    }

    fn in_memory(s: &AuthState) -> usize {
        s.inner.signed_out.lock().ids.len()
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
        s.revoke_session(&tok).unwrap();
        assert!(!s.verify_session(&tok));
        assert!(!s.verify_session("garbage"));
    }

    #[test]
    fn only_a_live_session_is_recorded_as_signed_out() {
        let (s, clock) = with_clock();
        let (tok, _) = s.issue_session().unwrap();
        let (payload, mac) = tok.rsplit_once('.').unwrap();
        let mut fields = payload.split('.');
        let (epoch, exp) = (fields.next().unwrap(), fields.next().unwrap());
        for i in 0..50 {
            for bad in [
                format!("{epoch}.{exp}.{i:032x}.{mac}"),
                format!("{epoch}.{exp}.{i:032x}.{}", "0".repeat(64)),
                format!("{epoch}.{exp}.{i}"),
                format!("a.b.{i}.d"),
                format!("..{i}."),
                format!("{payload}.not-hex-{i}"),
                String::new(),
            ] {
                s.revoke_session(&bad).unwrap();
            }
        }
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));
        assert!(s.verify_session(&tok));

        // Of an older epoch.
        s.logout_all().unwrap();
        s.revoke_session(&tok).unwrap();
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));

        // Expired.
        let (tok, _) = s.issue_session().unwrap();
        clock.advance(Duration::days(8));
        assert!(!s.verify_session(&tok));
        s.revoke_session(&tok).unwrap();
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));

        // A live one is recorded once, without its id.
        let (tok, _) = s.issue_session().unwrap();
        for _ in 0..3 {
            s.revoke_session(&tok).unwrap();
        }
        assert_eq!((stored(&s), in_memory(&s)), (1, 1));
        let (rows, _) = s.db.portal_signed_out().unwrap();
        assert!(!tok.contains(&rows[0].0));
    }

    #[test]
    fn a_signed_out_session_stays_out_after_the_database_is_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let open = || {
            AuthState::new(
                ConfigStore::new(RouterConfig::default(), None).unwrap(),
                Database::open(dir.path()).unwrap(),
                vault.clone(),
                system_clock(),
            )
            .unwrap()
        };
        let s = open();
        let (out, _) = s.issue_session().unwrap();
        let (kept, _) = s.issue_session().unwrap();
        s.revoke_session(&out).unwrap();
        drop(s);
        let s = open();
        assert!(!s.verify_session(&out));
        assert!(s.verify_session(&kept));
    }

    #[test]
    fn a_sign_out_stored_by_another_process_is_noticed() {
        let old = state();
        let (a, _) = old.issue_session().unwrap();
        let (b, _) = old.issue_session().unwrap();
        let (c, _) = old.issue_session().unwrap();
        // A hot swap: the new process has loaded its state, the old one still
        // answers an open connection.
        let new = reopened(&old);
        assert!(new.verify_session(&a));
        old.revoke_session(&a).unwrap();
        assert!(!new.verify_session(&a));
        // Also when this process signs one out before it looked.
        old.revoke_session(&b).unwrap();
        new.revoke_session(&c).unwrap();
        for tok in [&a, &b, &c] {
            assert!(!new.verify_session(tok) && !old.verify_session(tok));
        }
    }

    #[test]
    fn expired_sign_outs_are_pruned() {
        let (s, clock) = with_clock();
        let (a, _) = s.issue_session().unwrap();
        s.revoke_session(&a).unwrap();
        clock.advance(Duration::days(6));
        let (b, _) = s.issue_session().unwrap();
        s.revoke_session(&b).unwrap();
        assert_eq!((stored(&s), in_memory(&s)), (2, 2));
        // `a` is past its 7 days: the next insert drops it.
        clock.advance(Duration::days(2));
        let (c, _) = s.issue_session().unwrap();
        s.revoke_session(&c).unwrap();
        assert_eq!((stored(&s), in_memory(&s)), (2, 2));
        assert!(!s.verify_session(&b) && !s.verify_session(&c));
        // So does a start.
        clock.advance(Duration::days(30));
        let s = reopened(&s);
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));
    }

    #[test]
    fn ending_every_session_clears_the_sign_outs() {
        let s = state();
        let (a, _) = s.issue_session().unwrap();
        s.revoke_session(&a).unwrap();
        s.logout_all().unwrap();
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));
        assert!(!s.verify_session(&a));

        let (b, _) = s.issue_session().unwrap();
        let (c, _) = s.issue_session().unwrap();
        s.revoke_session(&b).unwrap();
        s.set_portal_password_hash("h").unwrap();
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));
        assert!(!s.verify_session(&b) && !s.verify_session(&c));

        // Sign-outs of the new epoch are kept.
        let (d, _) = s.issue_session().unwrap();
        s.revoke_session(&d).unwrap();
        assert!(!s.verify_session(&d) && !reopened(&s).verify_session(&d));
    }

    #[test]
    fn a_sign_out_that_cannot_be_stored_fails_but_still_ends_the_session() {
        let s = state();
        let (a, _) = s.issue_session().unwrap();
        let (b, _) = s.issue_session().unwrap();
        let refuse = |on: i64| {
            s.db.with(|c| c.pragma_update(None, "query_only", on))
                .unwrap()
        };
        refuse(1);
        assert!(s.revoke_session(&a).is_err());
        assert!(!s.verify_session(&a));
        assert!(s.verify_session(&b));
        refuse(0);
        assert_eq!(stored(&s), 0);
        // Loading other rows does not bring it back; trying again stores it.
        reopened(&s).revoke_session(&b).unwrap();
        assert!(!s.verify_session(&b) && !s.verify_session(&a));
        s.revoke_session(&a).unwrap();
        assert!(!reopened(&s).verify_session(&a));

        // With the epoch unreadable too, the session is still over here.
        let (c, _) = s.issue_session().unwrap();
        let rename = |from: &str, to: &str| {
            s.db.with(|conn| conn.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}")))
                .unwrap()
        };
        rename("portal_auth", "away");
        assert!(s.revoke_session(&c).is_err());
        rename("away", "portal_auth");
        assert!(!s.verify_session(&c));
    }

    #[test]
    fn a_signed_out_session_stays_out_while_every_session_is_being_ended() {
        let s = state();
        let (tok, _) = s.issue_session().unwrap();
        s.revoke_session(&tok).unwrap();
        // What `end_sessions` does, with a check arriving in the middle.
        let mut signed_out = s.inner.signed_out.lock();
        let check = {
            let (s, tok) = (s.clone(), tok.clone());
            std::thread::spawn(move || s.verify_session(&tok))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        s.db.bump_portal_session_epoch().unwrap();
        signed_out.ids.clear();
        drop(signed_out);
        assert!(!check.join().unwrap());
    }

    #[test]
    fn a_start_needs_the_stored_sign_outs_but_not_the_prune() {
        let s = state();
        let (tok, _) = s.issue_session().unwrap();
        s.revoke_session(&tok).unwrap();
        s.db.with(|c| c.pragma_update(None, "query_only", 1))
            .unwrap();
        assert!(s.db.prune_portal_signed_out(Utc::now()).is_err());
        assert!(!reopened(&s).verify_session(&tok));
        s.db.with(|c| c.pragma_update(None, "query_only", 0))
            .unwrap();
        s.db.with(|c| c.execute_batch("DROP TABLE portal_signed_out"))
            .unwrap();
        assert!(
            AuthState::new(
                s.config.clone(),
                s.db.clone(),
                s.vault.clone(),
                s.clock.clone()
            )
            .is_err()
        );
    }

    #[test]
    fn a_session_issued_for_a_replaced_password_is_over() {
        let s = state();
        let before = s.db.portal_session_epoch().unwrap();
        s.set_portal_password_hash("h").unwrap();
        let (tok, _) = s.issue_session_for(before).unwrap();
        assert!(!s.verify_session(&tok));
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
        let restarted = reopened(&s);
        assert!(!restarted.verify_session(&a));
        let (c, _) = restarted.issue_session().unwrap();
        assert!(restarted.verify_session(&c));
    }

    #[test]
    fn login_throttle_is_per_ip() {
        let (s, clock) = with_clock();
        for _ in 0..LOGIN_FAILURES_PER_IP {
            assert!(s.begin_login("10.0.0.1").is_some());
        }
        assert!(s.begin_login("10.0.0.1").is_none());
        assert!(
            s.begin_login("10.0.0.2").is_some(),
            "other clients are not locked out"
        );
        clock.advance(Duration::minutes(6));
        assert!(s.begin_login("10.0.0.1").is_some());
    }

    #[test]
    fn a_successful_login_takes_back_only_its_own_attempt() {
        let s = state();
        for _ in 0..LOGIN_FAILURES_PER_IP - 1 {
            assert!(s.begin_login("10.0.0.1").is_some());
        }
        for _ in 0..3 {
            let ok = s.begin_login("10.0.0.1").unwrap();
            assert!(s.begin_login("10.0.0.1").is_none());
            s.login_succeeded(ok);
        }
        assert!(s.begin_login("10.0.0.1").is_some());
        assert!(s.begin_login("10.0.0.1").is_none());
    }

    #[test]
    fn login_throttle_has_a_global_ceiling() {
        let s = state();
        for i in 0..LOGIN_FAILURES_GLOBAL {
            assert!(s.begin_login(&format!("c{i}")).is_some());
        }
        assert!(s.begin_login("another").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn password_hashes_run_a_few_at_a_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = state();
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let jobs = (0..PASSWORD_HASHES_AT_ONCE * 4).map(|_| {
            let (running, most) = (running.clone(), most.clone());
            s.hash_off_thread(move || {
                most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(20));
                running.fetch_sub(1, Ordering::SeqCst);
            })
        });
        for done in futures::future::join_all(jobs).await {
            done.unwrap();
        }
        assert_eq!(most.load(Ordering::SeqCst), PASSWORD_HASHES_AT_ONCE);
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
