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
use pill_router_core::storage::{ApiKeyRecord, McpScope, PortalPasswordBy};
use pill_router_core::{
    CallerIdentity, CallerPolicy, ConfigStore, CoreResult, Database, SecretString, SharedClock,
    Vault,
};
use pill_router_mcp::McpCaller;

pub const SESSION_COOKIE: &str = "pr_session";
/// Marks a browser that has signed in before ([`AuthState::known_device`]).
pub const DEVICE_COOKIE: &str = "pr_device";
/// How long a browser stays known after its last sign-in.
pub const DEVICE_DAYS: i64 = 180;

/// What a token's signature covers before its payload. A payload starts with
/// a number, so neither kind of token can pass as the other.
const SESSION_DOMAIN: &str = "";
const DEVICE_DOMAIN: &str = "pill-router:device:v1:";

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
    /// Failed sign-ins per known device or client address.
    login_failures: Mutex<HashMap<LoginClient, VecDeque<DateTime<Utc>>>>,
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

/// A token whose signature is ours and whose time is not up.
struct SignedToken<'a> {
    epoch: i64,
    expires: DateTime<Utc>,
    id: &'a str,
}

/// A session's [`SignedToken`].
struct SignedSession {
    epoch: i64,
    expires: DateTime<Utc>,
    /// SHA-256 hex of the token's random id.
    id_hash: String,
}

/// The random id of a browser that has signed in before. No `Debug`: it is
/// never logged.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

/// Whom a sign-in attempt is counted against.
#[derive(Clone, PartialEq, Eq, Hash)]
enum LoginClient {
    Address(String),
    Device(DeviceId),
}

/// What became of a new portal password
/// ([`AuthState::change_portal_password`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordChange {
    /// Stored, which began this epoch. `signed_in`: for a live session.
    Stored { epoch: i64, signed_in: bool },
    /// Not stored: the request has no live session and needs one.
    SignInRequired,
    /// Not stored: a hot swap made another process the router, and this one
    /// cannot know its rules.
    RulesUnknown,
}

/// A sign-in attempt counted as failed until [`AuthState::login_succeeded`]
/// takes it back, so attempts still being checked count too.
#[must_use]
pub struct LoginAttempt {
    client: LoginClient,
    at: DateTime<Utc>,
}

/// Failed sign-ins tolerated per client address (a /64 for IPv6) per 5
/// minutes.
pub const LOGIN_FAILURES_PER_IP: usize = 10;
/// Failed sign-ins tolerated across all client addresses per 5 minutes.
pub const LOGIN_FAILURES_GLOBAL: usize = 200;
/// Failed sign-ins tolerated per known device per 5 minutes.
pub const LOGIN_FAILURES_PER_DEVICE: usize = 10;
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

/// The values of every cookie called `name`, in the order sent.
fn cookies<'a>(headers: &'a HeaderMap, name: &'a str) -> impl Iterator<Item = &'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .filter(move |(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// 128 random bits, hex.
fn random_id() -> String {
    let mut id = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut id);
    hex::encode(id)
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
        let token = self.issue_token(SESSION_DOMAIN, epoch, expires, &random_id())?;
        Ok((token, expires))
    }

    /// `<epoch>.<expiry>.<id>.<mac>`, signed over `domain` and the payload.
    fn issue_token(
        &self,
        domain: &str,
        epoch: i64,
        expires: DateTime<Utc>,
        id: &str,
    ) -> anyhow::Result<String> {
        let payload = format!("{epoch}.{}.{id}", expires.timestamp());
        let mac = self.sign(&format!("{domain}{payload}"))?;
        Ok(format!("{payload}.{mac}"))
    }

    /// Invalidate every outstanding portal session.
    pub fn logout_all(&self) -> CoreResult<i64> {
        // Held across the write: a session of the new epoch signed out right
        // after it must not be dropped with the sign-outs this makes redundant.
        let mut signed_out = self.inner.signed_out.lock();
        let epoch = self.db.bump_portal_session_epoch()?;
        signed_out.ids.clear();
        Ok(epoch)
    }

    /// Store a new portal password hash for the request with `headers` and
    /// invalidate every outstanding portal session with it. [`portal_gate`]
    /// let the request in before its password was hashed, so its rule is
    /// checked again in the same step: a session ended meanwhile changes
    /// nothing. Nor does anyone where the rules cannot be known any more.
    pub fn change_portal_password(
        &self,
        headers: &HeaderMap,
        hash: &str,
    ) -> anyhow::Result<PasswordChange> {
        // Held from the check to the write, like in `logout_all`.
        let mut signed_out = self.inner.signed_out.lock();
        // Read ahead: this may need the database, which the write has to itself.
        let session = match Self::session_from_headers(headers) {
            Some(token) => self.read_session(&token),
            None => Ok(None),
        };
        let mut signed_in = false;
        let mut known = true;
        // The write may first wait for another process, so what can change
        // meanwhile (the portal's mode, the time) is read once it is its turn.
        let stored = self.db.set_portal_password_by(hash, || {
            // After a hot swap the other process may have changed the mode.
            known = self.config.follow_after_handover().is_ok();
            if !known {
                return PortalPasswordBy::Nobody;
            }
            if self.config.current().auth.portal == PortalAuthMode::None {
                return PortalPasswordBy::Anyone;
            }
            match &session {
                // The database knows every sign-out but one it could not store.
                Ok(Some(s))
                    if self.clock.now() < s.expires && !signed_out.ids.contains_key(&s.id_hash) =>
                {
                    signed_in = true;
                    PortalPasswordBy::Session {
                        epoch: s.epoch,
                        id_hash: &s.id_hash,
                    }
                }
                _ => PortalPasswordBy::Nobody,
            }
        })?;
        let Some(epoch) = stored else {
            if !known {
                return Ok(PasswordChange::RulesUnknown);
            }
            // Refused for want of a session, unless it could not be read.
            session?;
            return Ok(PasswordChange::SignInRequired);
        };
        signed_out.ids.clear();
        Ok(PasswordChange::Stored { epoch, signed_in })
    }

    /// Read a token signed for `domain`: `None` unless its signature
    /// (compared in constant time) is ours and it has not expired. The caller
    /// still checks the epoch.
    fn read_token<'a>(
        &self,
        domain: &str,
        token: &'a str,
    ) -> anyhow::Result<Option<SignedToken<'a>>> {
        let key = self.session_key()?;
        let mut mac = Hmac::<Sha256>::new_from_slice(key.expose().as_bytes())
            .map_err(|e| anyhow::anyhow!("hmac: {e}"))?;
        Ok((|| {
            let (payload, mac_hex) = token.rsplit_once('.')?;
            mac.update(domain.as_bytes());
            mac.update(payload.as_bytes());
            mac.verify_slice(&hex::decode(mac_hex).ok()?).ok()?;
            let mut fields = payload.splitn(3, '.');
            let epoch = fields.next()?.parse().ok()?;
            let expires = DateTime::from_timestamp(fields.next()?.parse().ok()?, 0)?;
            let id = fields.next()?;
            (self.clock.now() < expires).then_some(SignedToken { epoch, expires, id })
        })())
    }

    /// Read a session token ([`Self::read_token`]). The caller still checks
    /// the epoch and the sign-outs.
    fn read_session(&self, token: &str) -> anyhow::Result<Option<SignedSession>> {
        Ok(self
            .read_token(SESSION_DOMAIN, token)?
            .map(|t| SignedSession {
                epoch: t.epoch,
                expires: t.expires,
                id_hash: hex::encode(Sha256::digest(t.id)),
            }))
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

    /// The known device a request comes from: a browser that signed in before,
    /// within [`DEVICE_DAYS`] and since the last time every session was ended.
    /// `None` also when the current epoch cannot be read.
    pub fn known_device(&self, headers: &HeaderMap) -> Option<DeviceId> {
        cookies(headers, DEVICE_COOKIE).find_map(|token| {
            let t = self.read_token(DEVICE_DOMAIN, token).ok()??;
            let epoch = self.db.portal_session_epoch().ok()?;
            (t.epoch == epoch).then(|| DeviceId(t.id.to_string()))
        })
    }

    /// Login throttle for a browser that has not signed in before: per client
    /// address, a /64 for IPv6 (10 failures / 5 min), plus a ceiling over all
    /// of them. A flood can use both up and so lock out every such browser,
    /// but no known device ([`Self::begin_device_login`]). `None` when
    /// throttled; otherwise the attempt already counts as a failure, so
    /// parallel attempts cannot pass the limit together.
    pub fn begin_login(&self, client: &str) -> Option<LoginAttempt> {
        self.begin_attempt(LoginClient::Address(client.to_string()))
    }

    /// [`Self::begin_login`] for a known device: only its own failures count
    /// (10 / 5 min), and they count against nobody else.
    pub fn begin_device_login(&self, device: &DeviceId) -> Option<LoginAttempt> {
        self.begin_attempt(LoginClient::Device(device.clone()))
    }

    fn begin_attempt(&self, client: LoginClient) -> Option<LoginAttempt> {
        let mut g = self.inner.login_failures.lock();
        let now = self.clock.now();
        g.retain(|_, q| {
            while q.front().is_some_and(|t| now - *t > Duration::minutes(5)) {
                q.pop_front();
            }
            !q.is_empty()
        });
        let mine = g.get(&client).map_or(0, VecDeque::len);
        let throttled = match client {
            LoginClient::Device(_) => mine >= LOGIN_FAILURES_PER_DEVICE,
            LoginClient::Address(_) => {
                let total: usize = g
                    .iter()
                    .filter(|(c, _)| matches!(c, LoginClient::Address(_)))
                    .map(|(_, q)| q.len())
                    .sum();
                mine >= LOGIN_FAILURES_PER_IP || total >= LOGIN_FAILURES_GLOBAL
            }
        };
        if throttled {
            return None;
        }
        g.entry(client.clone()).or_default().push_back(now);
        Some(LoginAttempt { client, at: now })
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
        self.cookie(SESSION_COOKIE, "/", token, expires)
    }

    /// The cookie that makes a browser a known device of `epoch`: `device`
    /// again, or a new one.
    pub fn device_cookie(
        &self,
        epoch: i64,
        device: Option<DeviceId>,
    ) -> anyhow::Result<HeaderValue> {
        let id = device.map_or_else(random_id, |d| d.0);
        let expires = self.clock.now() + Duration::days(DEVICE_DAYS);
        let token = self.issue_token(DEVICE_DOMAIN, epoch, expires, &id)?;
        Ok(self.cookie(DEVICE_COOKIE, "/api/auth", &token, expires))
    }

    fn cookie(&self, name: &str, path: &str, token: &str, expires: DateTime<Utc>) -> HeaderValue {
        let secure = self
            .config
            .current()
            .server
            .public_url
            .as_deref()
            .is_some_and(|u| u.starts_with("https://"));
        let max_age = (expires - self.clock.now()).num_seconds().max(0);
        let v = format!(
            "{name}={token}; Path={path}; HttpOnly; SameSite=Lax; Max-Age={max_age}{}",
            if secure { "; Secure" } else { "" }
        );
        HeaderValue::from_str(&v).unwrap_or_else(|_| HeaderValue::from_static(""))
    }

    pub fn clear_cookie() -> HeaderValue {
        HeaderValue::from_static("pr_session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
    }

    pub fn session_from_headers(headers: &HeaderMap) -> Option<String> {
        cookies(headers, SESSION_COOKIE).next().map(str::to_string)
    }

    pub fn portal_authenticated(&self, headers: &HeaderMap) -> bool {
        match self.config.current().auth.portal {
            PortalAuthMode::None => true,
            PortalAuthMode::Password => self.has_live_session(headers),
        }
    }

    /// Whether portal sign-in uses a password and the request carries a live
    /// session (an open portal asks for none).
    pub fn portal_signed_in(&self, headers: &HeaderMap) -> bool {
        self.config.current().auth.portal == PortalAuthMode::Password
            && self.has_live_session(headers)
    }

    fn has_live_session(&self, headers: &HeaderMap) -> bool {
        Self::session_from_headers(headers).is_some_and(|t| self.verify_session(&t))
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
        sign_in_required()
    }
}

/// The answer to a request that needs a live portal session and has none.
pub fn sign_in_required() -> Response {
    json_error(
        StatusCode::UNAUTHORIZED,
        "authentication_error",
        "sign in required",
    )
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

    /// Change the password on an open portal, which asks for no session.
    fn change_password(s: &AuthState) {
        assert_eq!(s.config.current().auth.portal, PortalAuthMode::None);
        let changed = s.change_portal_password(&HeaderMap::new(), "h").unwrap();
        assert!(matches!(
            changed,
            PasswordChange::Stored {
                signed_in: false,
                ..
            }
        ));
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
        change_password(&s);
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
        // What `logout_all` does, with a check arriving in the middle.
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
        change_password(&s);
        let (tok, _) = s.issue_session_for(before).unwrap();
        assert!(!s.verify_session(&tok));
    }

    fn ask_for_a_password(s: &AuthState) {
        s.config
            .update(|c| {
                c.auth.portal = PortalAuthMode::Password;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_refused_password_change_keeps_a_sign_out_that_was_not_stored() {
        let s = state();
        ask_for_a_password(&s);
        let (a, _) = s.issue_session().unwrap();
        let (b, _) = s.issue_session().unwrap();
        let read_only = |on: i64| {
            s.db.with(|c| c.pragma_update(None, "query_only", on))
                .unwrap()
        };
        read_only(1);
        assert!(s.revoke_session(&a).is_err());
        read_only(0);
        // Another process ends the session that asks.
        reopened(&s).revoke_session(&b).unwrap();
        let headers = with_cookie(&format!("pr_session={b}"));
        let refused = s.change_portal_password(&headers, "h").unwrap();
        assert_eq!(refused, PasswordChange::SignInRequired);
        assert_eq!(stored(&s), 1);
        assert!(!s.verify_session(&a) && !s.verify_session(&b));
    }

    #[test]
    fn a_password_change_needs_a_session_that_has_not_expired() {
        let (s, clock) = with_clock();
        ask_for_a_password(&s);
        let (tok, expires) = s.issue_session().unwrap();
        let headers = with_cookie(&format!("pr_session={tok}"));
        let change = |hash| s.change_portal_password(&headers, hash).unwrap();
        clock.set(expires);
        assert_eq!(change("a"), PasswordChange::SignInRequired);
        assert_eq!(s.db.portal_password_hash().unwrap(), None);
        assert_eq!(s.db.portal_session_epoch().unwrap(), 0);
        clock.set(expires - Duration::seconds(1));
        assert_eq!(
            change("a"),
            PasswordChange::Stored {
                epoch: 1,
                signed_in: true
            }
        );
        assert_eq!(change("b"), PasswordChange::SignInRequired);
        assert_eq!(s.db.portal_password_hash().unwrap().as_deref(), Some("a"));
    }

    thread_local! {
        /// Told once when this thread finds the database's write lock taken.
        static WAITING: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Two processes of a hot swap on one database.
    struct TwoProcesses {
        s: AuthState,
        other: AuthState,
        clock: ManualClock,
        _dir: tempfile::TempDir,
    }

    fn two_processes() -> TwoProcesses {
        let dir = tempfile::tempdir().unwrap();
        let clock = ManualClock::new(Utc::now());
        let config = ConfigStore::new(RouterConfig::default(), None).unwrap();
        let vault = Arc::new(Vault::new(MasterKey::generate()));
        let open = || {
            let db = Database::open(dir.path()).unwrap();
            db.release_lock();
            AuthState::new(config.clone(), db, vault.clone(), Arc::new(clock.clone())).unwrap()
        };
        let (s, other) = (open(), open());
        s.db.with(|c| {
            c.busy_handler(Some(|_| {
                if let Some(waiting) = WAITING.take() {
                    waiting.send(()).unwrap();
                }
                std::thread::yield_now();
                true
            }))
        })
        .unwrap();
        TwoProcesses {
            s,
            other,
            clock,
            _dir: dir,
        }
    }

    impl TwoProcesses {
        /// Change the password with the session `token` while the other
        /// process holds the write lock, which does `meanwhile` once the
        /// change waits for that lock.
        fn change_password(
            &self,
            token: &str,
            meanwhile: impl FnOnce(&rusqlite::Transaction<'_>),
        ) -> PasswordChange {
            let headers = with_cookie(&format!("pr_session={token}"));
            let (waiting, waits) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let change = self.other.db.tx_immediate(|t| {
                    let change = scope.spawn(move || {
                        WAITING.set(Some(waiting));
                        self.s.change_portal_password(&headers, "new").unwrap()
                    });
                    waits.recv().expect("the change waits for the write lock");
                    // No sign-out of this process can come in between.
                    assert!(self.s.inner.signed_out.try_lock().is_none());
                    meanwhile(t);
                    Ok(change)
                });
                change.unwrap().join().unwrap()
            })
        }

        fn assert_nothing_stored(&self) {
            assert_eq!(self.s.db.portal_password_hash().unwrap(), None);
            assert_eq!(self.s.db.portal_session_epoch().unwrap(), 0);
        }
    }

    #[test]
    fn a_session_that_expires_while_its_password_change_waits_changes_nothing() {
        let p = two_processes();
        ask_for_a_password(&p.s);
        let (tok, expires) = p.s.issue_session().unwrap();
        let changed = p.change_password(&tok, |_| p.clock.set(expires));
        assert_eq!(changed, PasswordChange::SignInRequired);
        p.assert_nothing_stored();
    }

    #[test]
    fn a_sign_out_pruned_while_a_password_change_waits_still_counts() {
        let p = two_processes();
        ask_for_a_password(&p.s);
        let (tok, expires) = p.s.issue_session().unwrap();
        p.other.revoke_session(&tok).unwrap();
        let changed = p.change_password(&tok, |t| {
            p.clock.set(expires);
            let pruned = t.execute("DELETE FROM portal_signed_out", []).unwrap();
            assert_eq!(pruned, 1);
        });
        assert_eq!(changed, PasswordChange::SignInRequired);
        p.assert_nothing_stored();
    }

    #[test]
    fn sign_in_turned_on_while_a_password_change_waits_asks_for_a_session() {
        let p = two_processes();
        // Reads the signing key, so the change waits at the password write.
        p.s.issue_session().unwrap();
        let changed = p.change_password("", |_| ask_for_a_password(&p.s));
        assert_eq!(changed, PasswordChange::SignInRequired);
        p.assert_nothing_stored();

        let p = two_processes();
        let (tok, _) = p.s.issue_session().unwrap();
        let changed = p.change_password(&tok, |_| ask_for_a_password(&p.s));
        assert_eq!(
            changed,
            PasswordChange::Stored {
                epoch: 1,
                signed_in: true
            }
        );
    }

    /// The same after a hot swap, with the change made by the new process.
    #[test]
    fn a_handed_over_process_reads_the_portals_mode_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, "[auth]\nportal = \"none\"\n").unwrap();
        let mut s = state();
        s.config = ConfigStore::load(&path).unwrap();
        s.config.set_handed_over(true);
        std::fs::write(&path, "[auth]\nportal = \"password\"\n").unwrap();
        let got = s.change_portal_password(&HeaderMap::new(), "h").unwrap();
        assert_eq!(got, PasswordChange::SignInRequired);
        assert_eq!(s.db.portal_password_hash().unwrap(), None);
    }

    /// The new process saved what this one cannot read while the password was
    /// hashed: not even a live session changes it here.
    #[test]
    fn a_handed_over_process_that_cannot_know_the_rules_stores_no_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let rules = "[auth]\nportal = \"password\"\n";
        for changed in [
            "[auth]\nportal = \"unheard-of\"\n".to_string(),
            format!("{rules}passkeys_only = true\n"),
        ] {
            std::fs::write(&path, rules).unwrap();
            let mut s = state();
            s.config = ConfigStore::load(&path).unwrap();
            let (tok, _) = s.issue_session().unwrap();
            let headers = with_cookie(&format!("pr_session={tok}"));
            s.config.set_handed_over(true);
            std::fs::write(&path, &changed).unwrap();
            let got = s.change_portal_password(&headers, "h").unwrap();
            assert_eq!(s.db.portal_password_hash().unwrap(), None, "{changed}");
            assert_eq!(s.db.portal_session_epoch().unwrap(), 0, "{changed}");
            assert_eq!(got, PasswordChange::RulesUnknown, "{changed}");
            assert!(s.verify_session(&tok), "{changed}");
        }
    }

    #[test]
    fn a_portal_opened_while_a_password_change_waits_asks_for_no_session() {
        let p = two_processes();
        ask_for_a_password(&p.s);
        let (tok, _) = p.s.issue_session().unwrap();
        p.other.revoke_session(&tok).unwrap();
        // The second has no session at all, not one that ended.
        for (token, epoch) in [(tok.as_str(), 1), ("", 2)] {
            ask_for_a_password(&p.s);
            let changed = p.change_password(token, |_| {
                p.s.config
                    .update(|c| {
                        c.auth.portal = PortalAuthMode::None;
                        Ok(())
                    })
                    .unwrap();
            });
            assert_eq!(
                changed,
                PasswordChange::Stored {
                    epoch,
                    signed_in: false
                }
            );
        }
    }

    #[test]
    fn a_session_that_cannot_be_read_matters_only_if_the_portal_asks_for_one() {
        let s = state();
        let (tok, _) = s.issue_session().unwrap();
        s.db.with(|c| c.execute("UPDATE portal_auth SET session_secret_ct=x'00'", []))
            .unwrap();
        // Has not read the signing key yet.
        let s = reopened(&s);
        let headers = with_cookie(&format!("pr_session={tok}"));
        ask_for_a_password(&s);
        assert!(s.change_portal_password(&headers, "h").is_err());
        assert_eq!(s.db.portal_password_hash().unwrap(), None);
        s.config
            .update(|c| {
                c.auth.portal = PortalAuthMode::None;
                Ok(())
            })
            .unwrap();
        let changed = s.change_portal_password(&headers, "h").unwrap();
        assert_eq!(
            changed,
            PasswordChange::Stored {
                epoch: 1,
                signed_in: false
            }
        );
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

    /// Request headers with `pair` (`name=value`) among other cookies.
    fn with_cookie(pair: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("a=1; {pair}; b=2")).unwrap(),
        );
        h
    }

    /// A new known device of the current epoch, as its `name=value` cookie.
    fn device_pair(s: &AuthState) -> String {
        let epoch = s.db.portal_session_epoch().unwrap();
        let cookie = s.device_cookie(epoch, None).unwrap();
        let pair = cookie.to_str().unwrap().split(';').next().unwrap();
        pair.to_string()
    }

    fn knows(s: &AuthState, pair: &str) -> bool {
        s.known_device(&with_cookie(pair)).is_some()
    }

    #[test]
    fn device_cookie_attributes() {
        let (s, _clock) = with_clock();
        let v = s.device_cookie(0, None).unwrap();
        let (_, attributes) = v.to_str().unwrap().split_once(';').unwrap();
        assert_eq!(
            attributes,
            " Path=/api/auth; HttpOnly; SameSite=Lax; Max-Age=15552000"
        );
        s.config
            .update(|c| {
                c.server.public_url = Some("https://router.example.com".into());
                Ok(())
            })
            .unwrap();
        let v = s.device_cookie(0, None).unwrap();
        assert!(v.to_str().unwrap().ends_with("; Secure"));
    }

    #[test]
    fn a_device_cookie_is_no_session_and_a_session_no_device_cookie() {
        let s = state();
        let pair = device_pair(&s);
        let device = pair.strip_prefix("pr_device=").unwrap();
        let (session, _) = s.issue_session().unwrap();
        assert!(knows(&s, &pair) && s.verify_session(&session));
        for token in [
            device.to_string(),
            format!("{DEVICE_DOMAIN}{device}"),
            format!("0.{device}"),
        ] {
            assert!(!s.verify_session(&token), "{token}");
            s.revoke_session(&token).unwrap();
        }
        assert_eq!((stored(&s), in_memory(&s)), (0, 0));
        assert!(!knows(&s, &format!("pr_device={session}")));
        assert!(!knows(&s, &format!("pr_session={device}")));
    }

    #[test]
    fn forged_expired_and_old_device_cookies_are_unknown() {
        let (s, clock) = with_clock();
        let pair = device_pair(&s);
        let token = pair.strip_prefix("pr_device=").unwrap();
        let (payload, mac) = token.rsplit_once('.').unwrap();
        for bad in [
            String::new(),
            "garbage".into(),
            payload.to_string(),
            format!("{payload}."),
            format!("{payload}.{}", "0".repeat(64)),
            format!("{payload}.{}", &mac[..62]),
            format!("{payload}0.{mac}"),
            format!("1{payload}.{mac}"),
        ] {
            assert!(!knows(&s, &format!("pr_device={bad}")), "{bad}");
        }
        // Signed with another router's key.
        assert!(!knows(&state(), &pair));
        // A bad one in front does not hide the good one.
        assert!(knows(&s, &format!("pr_device=garbage; {pair}")));
        // After a restart it still counts.
        assert!(knows(&reopened(&s), &pair));

        clock.advance(Duration::days(DEVICE_DAYS) - Duration::seconds(2));
        assert!(knows(&s, &pair));
        clock.advance(Duration::seconds(3));
        assert!(!knows(&s, &pair));

        let pair = device_pair(&s);
        s.logout_all().unwrap();
        assert!(!knows(&s, &pair));
        let pair = device_pair(&s);
        change_password(&s);
        assert!(!knows(&s, &pair));

        let pair = device_pair(&s);
        assert!(knows(&s, &pair));
        s.db.with(|c| c.execute_batch("ALTER TABLE portal_auth RENAME TO away"))
            .unwrap();
        assert!(!knows(&s, &pair), "the epoch cannot be read");
    }

    #[test]
    fn a_renewed_device_keeps_its_id_and_gets_a_new_expiry() {
        let (s, clock) = with_clock();
        let first = device_pair(&s);
        let device = s.known_device(&with_cookie(&first)).unwrap();
        clock.advance(Duration::days(DEVICE_DAYS - 1));
        let v = s.device_cookie(0, Some(device.clone())).unwrap();
        let renewed = v.to_str().unwrap().split(';').next().unwrap();
        clock.advance(Duration::days(DEVICE_DAYS - 1));
        assert!(!knows(&s, &first));
        assert!(s.known_device(&with_cookie(renewed)).unwrap() == device);
    }

    #[test]
    fn known_devices_are_counted_apart() {
        let (s, clock) = with_clock();
        let device = |s: &AuthState| s.known_device(&with_cookie(&device_pair(s))).unwrap();
        let (a, b) = (device(&s), device(&s));
        // A device's failures count against nobody else, not even an address
        // that reads like its id.
        for _ in 0..LOGIN_FAILURES_PER_DEVICE {
            assert!(s.begin_device_login(&a).is_some());
        }
        assert!(s.begin_device_login(&a).is_none());
        assert!(s.begin_login(&a.0).is_some());
        // Nor towards the ceiling, which stops no device.
        for i in 1..LOGIN_FAILURES_GLOBAL {
            assert!(s.begin_login(&format!("c{i}")).is_some());
        }
        assert!(s.begin_login("another").is_none());
        for _ in 0..LOGIN_FAILURES_PER_DEVICE - 1 {
            assert!(s.begin_device_login(&b).is_some());
        }
        // A success takes back only its own attempt.
        for _ in 0..3 {
            let ok = s.begin_device_login(&b).unwrap();
            assert!(s.begin_device_login(&b).is_none());
            s.login_succeeded(ok);
        }
        assert!(s.begin_device_login(&a).is_none());
        clock.advance(Duration::minutes(6));
        assert!(s.begin_device_login(&a).is_some());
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
