//! Subscription credential lifecycle: vault <-> harness-home reconciliation and
//! the single-flight OAuth refresher.
//!
//! Harnesses (Claude Code, Codex...) refresh and rotate their own OAuth tokens
//! inside their isolated home. Refresh tokens are often single-use, so the
//! vault copy must never clobber a newer home copy: [`reconcile_home_credential`]
//! syncs a newer home credential back into the vault before anything is
//! written into the home, and only writes vault -> home when the home copy is
//! missing or strictly older.
//!
//! [`OAuthRefresher`] implements [`CredentialRefresher`] for the pollers,
//! redeemers and the proxy's opt-in OAuth executors: at most one
//! `grant_type=refresh_token` exchange runs per account at a time, rotated
//! tokens are persisted to the vault (and the home) before they are returned,
//! and the account is only marked `needs_signin` when refresh is impossible.
//! A caller may go away at any time (a client that disconnects drops its
//! request, refresh included), but the provider spends the refresh token as
//! soon as it is sent: from there on the work runs on its own task and ends
//! without the caller (see [`run_to_end`]). What became of the account
//! meanwhile wins over the answer: a credential that is no longer the one sent
//! (a sign-in replaced it, or the account was removed) is left as it is (see
//! [`replaced_since`]).
//!
//! The refresher never contacts an OAuth token endpoint for Antigravity, Muse
//! or Grok, and never marks them `needs_signin`: their harness rotates its own
//! credential and reports auth state over ACP. The one exception lives in the
//! harness manager, which renews an expired Antigravity access token right
//! before spawning its harness (see `HarnessManager::child`).
//!
//! Grok's sign-in belongs to its CLI: every copy in the vault came from the
//! `auth.json` in the account's home, which the CLI renews and, once its
//! refresh token is refused, empties. So that file always wins, whatever its
//! age, and the vault copy is only written into a home that has none. For an
//! account connected to xAI directly (`http_oauth_enabled`), the refresher
//! asks the CLI to renew a token about to end ([`CliRenewal`]), then reads the
//! file again: what the CLI answers is never used.
//!
//! A refresh rejected with `invalid_grant` first re-reads the harness home: a
//! harness that rotated the single-use refresh token on disk wins the race,
//! and its newer credential is synced into the vault instead of flagging the
//! account. While a harness process is live for an account, proactive
//! (pre-expiry) refresh is skipped so the harness rotates it.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use futures::future::BoxFuture;
use parking_lot::Mutex;
use pill_router_core::grok::{NoToken, Token};
use pill_router_core::netguard::{Destination, OutboundClient, error_text};
use pill_router_core::{
    ConfigStore, CoreError, CoreResult, CredentialRefresher, Database, OAuthCredential,
    SecretString, SubscriptionProvider, Vault,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::time::Instant;
use tracing::Instrument;

use crate::harness::{account_home, materialize_credential_with, read_home_credential};
use crate::removal::{configured, unless_removed};
use crate::signin::{SigninEndpoints, SigninSettingsSource, TokenFormat};

pub use pill_router_core::credentials::META_VAULT_WRITTEN;
/// Account meta key: mtime of the credential file pill-router last wrote into the home.
pub const META_HOME_WRITTEN: &str = "cred_home_written_at";
/// Account meta key: the token endpoint rejected pill-router's own renewal of
/// the stored credential. The value is the reason, the same text as the stored
/// `needs_signin` has. Antigravity's quota probes skip the account while it is
/// set; storing any new credential (a sign-in, a successful renewal, a
/// harness-rotated token) clears it and lifts that block.
pub const META_RENEWAL_REJECTED: &str = "cred_renewal_rejected";

/// Refresh this long before the access token expires.
pub const REFRESH_SKEW_SECS: i64 = 300;

fn meta_time(db: &Database, id: &str, key: &str) -> Option<DateTime<Utc>> {
    db.account_meta(id, key)
        .ok()
        .flatten()
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|d| d.with_timezone(&Utc))
}

/// Decrypt an account's vault credential (Muse and Grok store the CLI file
/// verbatim).
pub fn load_vault_credential(
    db: &Database,
    vault: &Vault,
    provider: SubscriptionProvider,
    account_id: &str,
) -> CoreResult<Option<OAuthCredential>> {
    let Some(secret) = db.account_credential_secret(vault, account_id)? else {
        return Ok(None);
    };
    Ok(Some(match provider {
        SubscriptionProvider::Muse => {
            OAuthCredential::from_secret(&secret).unwrap_or(OAuthCredential {
                access_token: secret.clone(),
                ..Default::default()
            })
        }
        _ => OAuthCredential::from_secret(&secret)?,
    }))
}

/// Run `write` while no other caller of this changes the account's stored
/// credential or its home copy, so whoever looks at both, then writes, acts on
/// what is there. Held only for such short local work, never for an exchange,
/// and not reentrant. It covers this process alone.
pub fn credential_writes<T>(account_id: &str, write: impl FnOnce() -> T) -> T {
    static LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    let lock = LOCKS
        .lock()
        .entry(account_id.to_string())
        .or_default()
        .clone();
    let _writing = lock.lock();
    write()
}

/// What took the place of `sent`, the credential an exchange was made with,
/// while its answer was awaited: `None` while `sent` is still the stored one,
/// `NotFound` once the account has no credential (it was removed). Ask inside
/// [`credential_writes`], before acting on the answer.
pub(crate) fn replaced_since(
    db: &Database,
    vault: &Vault,
    provider: SubscriptionProvider,
    account_id: &str,
    sent: &OAuthCredential,
) -> CoreResult<Option<OAuthCredential>> {
    let Some(stored) = load_vault_credential(db, vault, provider, account_id)? else {
        return Err(CoreError::NotFound(format!(
            "account `{account_id}`: its credential was removed during a token refresh"
        )));
    };
    if same_tokens(&stored, sent) {
        return Ok(None);
    }
    tracing::info!(
        account = account_id,
        "the credential was replaced during its token refresh; keeping the new one"
    );
    Ok(Some(stored))
}

/// Whether `cred` provably belongs to another identity (for Codex, another
/// workspace) than the credential stored for `account_id`: both say whose
/// they are. A stored one that is missing or cannot be read proves nothing.
fn another_identity(
    db: &Database,
    vault: &Vault,
    account_id: &str,
    cred: &OAuthCredential,
) -> bool {
    let secret = db
        .account_credential_secret(vault, account_id)
        .ok()
        .flatten();
    let old = secret.and_then(|s| OAuthCredential::from_secret(&s).ok());
    match (old.and_then(|c| c.account_ref), &cred.account_ref) {
        (Some(old), Some(new)) => old != *new,
        _ => false,
    }
}

/// Seal `cred` into the vault and record when it was written. A new
/// credential also lifts an earlier renewal rejection
/// ([`META_RENEWAL_REJECTED`]) and the `needs_signin` stored for it: that
/// verdict was about the replaced one. So were the banked resets stored for
/// the account, when the new one is [`another_identity`]'s: they go too, and
/// the next poll brings its own. A live sign-in flag stays until a poll or a
/// sign-in clears it. Call it inside [`credential_writes`].
pub fn store_vault_credential(
    db: &Database,
    vault: &Vault,
    account_id: &str,
    cred: &OAuthCredential,
) -> CoreResult<()> {
    if another_identity(db, vault, account_id, cred) {
        db.save_grants(account_id, &[])?;
    }
    db.set_account_credential(vault, account_id, &cred.to_secret(), cred.expires_at)?;
    db.set_account_meta(account_id, META_VAULT_WRITTEN, &Utc::now().to_rfc3339())?;
    if let Some(why) = db.account_meta(account_id, META_RENEWAL_REJECTED)? {
        db.lift_signin_block(account_id, &why)?;
        db.delete_account_meta(account_id, META_RENEWAL_REJECTED)?;
    }
    Ok(())
}

/// The credential just stored came from a sign-in `at`. For a Claude Code
/// account, remember that, and when the login `ends` if the answer said so.
/// The credential is good either way, so a failure is only logged. Call it
/// inside [`credential_writes`].
pub(crate) fn record_login(
    db: &Database,
    provider: SubscriptionProvider,
    account_id: &str,
    at: DateTime<Utc>,
    ends: Option<DateTime<Utc>>,
) {
    if provider != SubscriptionProvider::ClaudeCode {
        return;
    }
    if let Err(e) = db.record_login(account_id, at, ends) {
        tracing::warn!(account = account_id, error = %e, "could not store when the login began");
    }
}

/// `cred`, just stored, came from a renewal, the router's or the harness's:
/// take in what it reported, `at`, about the end of the login. That is when it
/// was renewed, not when the router found out. A failure is only logged, as in
/// [`record_login`]. Call it inside [`credential_writes`].
fn note_login_end(
    db: &Database,
    provider: SubscriptionProvider,
    account_id: &str,
    cred: &OAuthCredential,
    at: DateTime<Utc>,
) {
    let (SubscriptionProvider::ClaudeCode, Some(ends)) = (provider, cred.login_ends_at) else {
        return;
    };
    if let Err(e) = db.note_login_end(account_id, ends, at, Utc::now()) {
        tracing::warn!(account = account_id, error = %e, "could not store when the login ends");
    }
}

/// Write `cred` into the account's `home` and record when. Call it inside
/// [`credential_writes`].
pub(crate) fn write_home(
    db: &Database,
    provider: SubscriptionProvider,
    account_id: &str,
    home: &Path,
    cred: &OAuthCredential,
    oauth: Option<&SigninEndpoints>,
) -> CoreResult<()> {
    let path = materialize_credential_with(provider, home, cred, oauth)?;
    if provider == SubscriptionProvider::Antigravity {
        // A new grant starts the token file over: keep its Cloud Code project.
        crate::antigravity_project::restore_into_token_file(db, account_id, home)?;
    }
    let mtime: DateTime<Utc> = std::fs::metadata(&path)?.modified()?.into();
    db.set_account_meta(account_id, META_HOME_WRITTEN, &mtime.to_rfc3339())?;
    Ok(())
}

/// When a file with this `mtime` was written: never later than now.
fn written_at(mtime: SystemTime) -> DateTime<Utc> {
    DateTime::from(mtime).min(Utc::now())
}

fn same_tokens(a: &OAuthCredential, b: &OAuthCredential) -> bool {
    a.access_token.expose() == b.access_token.expose()
        && a.refresh_token.as_ref().map(SecretString::expose)
            == b.refresh_token.as_ref().map(SecretString::expose)
}

/// Whether the home copy `h` (file mtime `mtime`) is newer than the vault copy `v`.
fn home_is_newer(
    db: &Database,
    account_id: &str,
    v: &OAuthCredential,
    h: &OAuthCredential,
    mtime: DateTime<Utc>,
) -> bool {
    if let (Some(he), Some(ve)) = (h.expires_at, v.expires_at)
        && he != ve
    {
        return he > ve;
    }
    if let Some(vault_at) = meta_time(db, account_id, META_VAULT_WRITTEN) {
        return mtime > vault_at;
    }
    if let Some(home_at) = meta_time(db, account_id, META_HOME_WRITTEN) {
        // The harness rewrote the file after pill-router last materialized it.
        return mtime > home_at + Duration::seconds(1);
    }
    false
}

/// Reconcile the vault credential with the harness-native credential file in
/// `home`. Returns the effective (newest) credential.
pub fn reconcile_home_credential(
    db: &Database,
    vault: &Vault,
    provider: SubscriptionProvider,
    account_id: &str,
    home: &Path,
) -> CoreResult<Option<OAuthCredential>> {
    reconcile_home_credential_with(db, vault, provider, account_id, home, None)
}

/// [`reconcile_home_credential`] with the effective OAuth client written into
/// harness credential files that name it (Antigravity).
pub fn reconcile_home_credential_with(
    db: &Database,
    vault: &Vault,
    provider: SubscriptionProvider,
    account_id: &str,
    home: &Path,
    oauth: Option<&SigninEndpoints>,
) -> CoreResult<Option<OAuthCredential>> {
    credential_writes(account_id, || {
        reconcile_in_turn(db, vault, provider, account_id, home, oauth)
    })
}

/// [`reconcile_home_credential_with`], inside [`credential_writes`].
pub(crate) fn reconcile_in_turn(
    db: &Database,
    vault: &Vault,
    provider: SubscriptionProvider,
    account_id: &str,
    home: &Path,
    oauth: Option<&SigninEndpoints>,
) -> CoreResult<Option<OAuthCredential>> {
    if provider == SubscriptionProvider::Grok {
        return reconcile_cli_file(db, vault, provider, account_id, home);
    }
    let v = load_vault_credential(db, vault, provider, account_id)?;
    let h = read_home_credential(provider, home);
    match (v, h) {
        (None, None) => Ok(None),
        (None, Some((h, mtime))) => {
            // Signed in from inside the harness: adopt it.
            store_vault_credential(db, vault, account_id, &h)?;
            let at = written_at(mtime);
            record_login(db, provider, account_id, at, None);
            note_login_end(db, provider, account_id, &h, at);
            Ok(Some(h))
        }
        (Some(v), None) => {
            write_home(db, provider, account_id, home, &v, oauth)?;
            Ok(Some(v))
        }
        (Some(v), Some((h, mtime))) => {
            if same_tokens(&v, &h) {
                return Ok(Some(v));
            }
            if home_is_newer(db, account_id, &v, &h, mtime.into()) {
                let merged = OAuthCredential {
                    refresh_token: h.refresh_token.clone().or(v.refresh_token.clone()),
                    id_token: h.id_token.clone().or(v.id_token.clone()),
                    account_ref: h.account_ref.clone().or(v.account_ref.clone()),
                    plan_tier: h.plan_tier.clone().or(v.plan_tier.clone()),
                    scopes: h.scopes.clone().or(v.scopes.clone()),
                    email: h.email.clone().or(v.email.clone()),
                    ..h
                };
                tracing::info!(
                    account = account_id,
                    "harness rotated its credential; synced it back into the vault"
                );
                store_vault_credential(db, vault, account_id, &merged)?;
                note_login_end(db, provider, account_id, &merged, written_at(mtime));
                Ok(Some(merged))
            } else {
                write_home(db, provider, account_id, home, &v, oauth)?;
                Ok(Some(v))
            }
        }
    }
}

/// [`reconcile_in_turn`] where the file in the home is the only source (Grok,
/// see the module docs). `None` when it holds no sign-in: the vault copy it
/// once had is of no more use, and is not put back.
fn reconcile_cli_file(
    db: &Database,
    vault: &Vault,
    provider: SubscriptionProvider,
    account_id: &str,
    home: &Path,
) -> CoreResult<Option<OAuthCredential>> {
    let stored = load_vault_credential(db, vault, provider, account_id)?;
    if !crate::harness::credential_path(provider, home).try_exists()? {
        if let Some(v) = &stored {
            write_home(db, provider, account_id, home, v, None)?;
        }
        return Ok(stored);
    }
    let Some((current, _)) = read_home_credential(provider, home) else {
        return Ok(None);
    };
    if !stored.is_some_and(|v| same_tokens(&v, &current)) {
        store_vault_credential(db, vault, account_id, &current)?;
    }
    Ok(Some(current))
}

/// Whether a harness process is currently live for an account id.
pub type LiveHarnessProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Asks the CLI of an account (by id) to renew its sign-in if it is due, and
/// returns once the CLI has answered. It starts the CLI when none runs. What
/// the CLI made of it is in its own file, not in the result.
pub type CliRenewal = Arc<dyn Fn(String) -> BoxFuture<'static, CoreResult<()>> + Send + Sync>;

/// How long a CLI that kept a token, though asked about it, is not asked about
/// it again: it renews by its own clock, which may be later than
/// [`REFRESH_SKEW_SECS`].
const ASK_AGAIN_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// The last time an account's CLI was asked to renew its token.
struct Asked {
    /// The token it was asked about.
    about: SecretString,
    /// Because xAI refused it, not for its age.
    refused: bool,
    answered: Instant,
}

/// Result of one token-endpoint exchange.
enum Exchange {
    Fresh(OAuthCredential),
    /// The endpoint (or the credential itself) rules out a refresh.
    Rejected(String),
}

/// Run `work` to its end on its own task, holding `turn` (the account's
/// renewal lock) until then. Dropping the returned future abandons the
/// result, not the work, so a rotated single-use refresh token is stored even
/// when nobody waits for it anymore, and the next caller gets its turn only
/// after that. `None` when the work panicked (which frees the lock too) or
/// the runtime is shutting down.
///
/// Take the lock before calling this: a caller dropped while it still waits
/// for its turn then starts nothing.
pub(crate) async fn run_to_end<T: Send + 'static>(
    turn: tokio::sync::OwnedMutexGuard<()>,
    work: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let work = async move {
        let _turn = turn;
        work.await
    };
    // Its log lines keep the caller's span (a request's, for one).
    let task = tokio::spawn(work.in_current_span());
    // The error is not passed on: it can quote the panic's message.
    task.await.ok()
}

/// Single-flight per-account OAuth refresher (see the module docs). Clones
/// share their locks.
#[derive(Clone)]
pub struct OAuthRefresher {
    config: ConfigStore,
    db: Database,
    vault: Arc<Vault>,
    data_dir: PathBuf,
    http: OutboundClient,
    settings: SigninSettingsSource,
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    live: Arc<Mutex<Option<LiveHarnessProbe>>>,
    cli: Arc<Mutex<Option<CliRenewal>>>,
    asked: Arc<Mutex<HashMap<String, Asked>>>,
}

impl OAuthRefresher {
    pub fn new(
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
        data_dir: impl Into<PathBuf>,
        http: OutboundClient,
        settings: impl Into<SigninSettingsSource>,
    ) -> Self {
        Self {
            config,
            db,
            vault,
            data_dir: data_dir.into(),
            http,
            settings: settings.into(),
            locks: Arc::default(),
            live: Arc::default(),
            cli: Arc::default(),
            asked: Arc::default(),
        }
    }

    /// How a Grok account's CLI is asked to renew its sign-in. Without it, a
    /// token is used until it ends.
    pub fn set_cli_renewal(&self, ask: CliRenewal) {
        *self.cli.lock() = Some(ask);
    }

    /// Skip proactive refresh while `probe(account_id)` reports a live harness.
    pub fn set_live_probe(&self, probe: LiveHarnessProbe) {
        *self.live.lock() = Some(probe);
    }

    fn harness_live(&self, account_id: &str) -> bool {
        let probe = self.live.lock().clone();
        probe.is_some_and(|p| p(account_id))
    }

    /// The harness rotated the credential on disk after `old` was read: sync
    /// it into the vault and return it. Inside [`credential_writes`].
    fn rotated_on_disk(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        old: &OAuthCredential,
    ) -> Option<OAuthCredential> {
        let home = account_home(&self.data_dir, provider, account_id);
        if !home.exists() {
            return None;
        }
        let settings = self.settings.resolve(&self.config);
        match reconcile_in_turn(
            &self.db,
            &self.vault,
            provider,
            account_id,
            &home,
            settings.endpoints(provider),
        ) {
            Ok(Some(c)) if !same_tokens(&c, old) => Some(c),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(account = account_id, error = %e, "cannot re-read the harness credential");
                None
            }
        }
    }

    fn provider_of(&self, account_id: &str) -> CoreResult<SubscriptionProvider> {
        if let Some(a) = self.config.current().account(account_id) {
            return Ok(a.provider);
        }
        self.db
            .get_account(account_id)?
            .map(|a| a.provider)
            .ok_or_else(|| CoreError::NotFound(format!("account `{account_id}`")))
    }

    fn lock_for(&self, account_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .entry(account_id.to_string())
            .or_default()
            .clone()
    }

    /// Current credential after syncing back any newer harness-rotated copy.
    fn current(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
    ) -> CoreResult<OAuthCredential> {
        let home = account_home(&self.data_dir, provider, account_id);
        let cred = if home.exists() {
            let settings = self.settings.resolve(&self.config);
            reconcile_home_credential_with(
                &self.db,
                &self.vault,
                provider,
                account_id,
                &home,
                settings.endpoints(provider),
            )?
        } else {
            load_vault_credential(&self.db, &self.vault, provider, account_id)?
        };
        cred.ok_or_else(|| {
            CoreError::NoCredential(format!(
                "needs_signin: account `{account_id}` has no credential"
            ))
        })
    }

    fn mark_needs_signin(&self, account_id: &str, why: &str) {
        // A change into needing sign-in is logged here, where it happens
        // (a later poll sees the status already set and stays quiet).
        let _ = pill_router_core::events::set_account_status_noting_signin(
            &self.db,
            account_id,
            "needs_signin",
            Some(why),
            chrono::Utc::now(),
        );
        // What tells the next good credential which block it ends.
        let _ = self
            .db
            .set_account_meta(account_id, META_RENEWAL_REJECTED, why);
    }

    async fn exchange(
        &self,
        provider: SubscriptionProvider,
        old: &OAuthCredential,
    ) -> CoreResult<Exchange> {
        if !provider.renews_over_http() {
            return Err(CoreError::Compliance(format!(
                "a {provider} credential is renewed by its own harness, never over HTTP"
            )));
        }
        let Some(refresh) = old.refresh_token.as_ref() else {
            return Ok(Exchange::Rejected(
                "credential expired and has no refresh token".into(),
            ));
        };
        let settings = self.settings.resolve(&self.config);
        let Some(ep) = settings.endpoints(provider) else {
            return Err(CoreError::Invalid(format!(
                "{provider} credentials cannot be refreshed over OAuth"
            )));
        };
        let mut fields: Vec<(&str, String)> = vec![
            ("grant_type", "refresh_token".into()),
            ("refresh_token", refresh.expose().to_string()),
        ];
        if let Some(id) = &ep.client_id {
            fields.push(("client_id", id.clone()));
        }
        if let Some(secret) = &ep.client_secret {
            fields.push(("client_secret", secret.expose().to_string()));
        }
        let rb = self
            .http
            .post(Destination::Account, &ep.token_url)
            .map_err(|why| CoreError::Invalid(format!("token refresh refused: {why}")))?
            .header("accept", "application/json")
            .timeout(std::time::Duration::from_secs(30));
        let rb = match ep.token_format {
            TokenFormat::Json => {
                let body: serde_json::Map<String, Value> = fields
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), Value::String(v)))
                    .collect();
                rb.json(&body)
            }
            TokenFormat::Form => rb.form(&fields),
        };
        let resp = rb
            .send()
            .await
            .map_err(|e| CoreError::Invalid(format!("token refresh failed: {}", error_text(e))))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let summary = crate::pollers::error_summary(&text);
            if matches!(status.as_u16(), 400 | 401 | 403) {
                return Ok(Exchange::Rejected(format!(
                    "refresh rejected (HTTP {}): {summary}",
                    status.as_u16()
                )));
            }
            return Err(CoreError::Invalid(format!(
                "token refresh failed (HTTP {}): {summary}",
                status.as_u16()
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|_| CoreError::Invalid("token endpoint returned invalid JSON".into()))?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let access = s("access_token")
            .ok_or_else(|| CoreError::Invalid("refresh response has no access_token".into()))?;
        let now = Utc::now();
        Ok(Exchange::Fresh(OAuthCredential {
            access_token: SecretString::new(access),
            // Providers that do not rotate refresh tokens omit them.
            refresh_token: s("refresh_token")
                .map(SecretString::new)
                .or_else(|| old.refresh_token.clone()),
            id_token: s("id_token")
                .map(SecretString::new)
                .or_else(|| old.id_token.clone()),
            // Out of range counts as missing: a 401 then renews the token.
            expires_at: crate::util::num(v.get("expires_in"))
                .and_then(|secs| crate::util::secs_from(now, secs)),
            account_ref: old.account_ref.clone(),
            plan_tier: old.plan_tier.clone(),
            // A refresh response may narrow the grant; otherwise keep what we had.
            scopes: OAuthCredential::parse_scope(v.get("scope").and_then(Value::as_str))
                .or_else(|| old.scopes.clone()),
            email: old.email.clone(),
            login_ends_at: crate::util::login_end_in(v.get("refresh_token_expires_in"), now),
        }))
    }

    /// [`Self::refresh_locked`], run to its end even if the caller goes away.
    async fn refresh(
        &self,
        turn: tokio::sync::OwnedMutexGuard<()>,
        provider: SubscriptionProvider,
        account_id: &str,
        old: OAuthCredential,
    ) -> CoreResult<OAuthCredential> {
        let (this, id) = (self.clone(), account_id.to_string());
        run_to_end(turn, async move {
            this.refresh_locked(provider, &id, &old).await
        })
        .await
        .unwrap_or_else(|| {
            Err(CoreError::Invalid(format!(
                "token refresh of account `{account_id}` ended unexpectedly"
            )))
        })
    }

    async fn refresh_locked(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        old: &OAuthCredential,
    ) -> CoreResult<OAuthCredential> {
        let answer = self.exchange(provider, old).await?;
        credential_writes(account_id, || {
            self.settle(provider, account_id, old, answer)
        })
    }

    /// Store what the exchange of `old` brought, unless `old` was replaced
    /// meanwhile. Inside [`credential_writes`].
    fn settle(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        old: &OAuthCredential,
        answer: Exchange,
    ) -> CoreResult<OAuthCredential> {
        if let Some(c) = replaced_since(&self.db, &self.vault, provider, account_id, old)? {
            return Ok(c);
        }
        let fresh = match answer {
            Exchange::Fresh(c) => c,
            Exchange::Rejected(why) => {
                // A harness may have used (and rotated) the single-use refresh
                // token first: its newer on-disk copy wins over needs_signin.
                if let Some(c) = self.rotated_on_disk(provider, account_id, old) {
                    tracing::info!(
                        account = account_id,
                        "refresh rejected but the harness rotated the credential; using its copy"
                    );
                    return Ok(c);
                }
                self.mark_needs_signin(account_id, &why);
                return Err(CoreError::NoCredential(format!(
                    "needs_signin: account `{account_id}`: {why}"
                )));
            }
        };
        // Persist before anyone can use the rotated token.
        store_vault_credential(&self.db, &self.vault, account_id, &fresh)?;
        note_login_end(&self.db, provider, account_id, &fresh, Utc::now());
        let home = account_home(&self.data_dir, provider, account_id);
        if home.exists() {
            let settings = self.settings.resolve(&self.config);
            write_home(
                &self.db,
                provider,
                account_id,
                &home,
                &fresh,
                settings.endpoints(provider),
            )?;
        }
        tracing::info!(account = account_id, "refreshed OAuth credential");
        Ok(fresh)
    }
}

/// The direct connection to xAI, for a Grok account that has it on.
impl OAuthRefresher {
    /// The sign-in as the account's CLI has it now, and the token in it.
    /// [`CoreError::NoCredential`] only when the CLI is signed out. Nothing is
    /// read or stored for an account that was removed
    /// ([`CoreError::NotFound`]) or is not connected directly
    /// ([`CoreError::Compliance`]), as it is configured now.
    fn cli_sign_in(&self, account_id: &str) -> CoreResult<(OAuthCredential, Token)> {
        let provider = SubscriptionProvider::Grok;
        let home = account_home(&self.data_dir, provider, account_id);
        let read = unless_removed(&self.config, account_id, |a| {
            if a.provider != provider || !a.http_oauth_enabled {
                return Err(CoreError::Compliance(format!(
                    "account `{account_id}` is not connected to xAI directly"
                )));
            }
            if !home.exists() {
                return load_vault_credential(&self.db, &self.vault, provider, account_id);
            }
            let cred = reconcile_in_turn(&self.db, &self.vault, provider, account_id, &home, None)?;
            // None is also what a file that cannot be read gives: no sign-out.
            if cred.is_none()
                && let Some(why) = unusable_sign_in(&home)
            {
                return Err(CoreError::Invalid(format!("account `{account_id}`: {why}")));
            }
            Ok(cred)
        });
        let cred = read.ok_or_else(|| {
            CoreError::NotFound(format!("account `{account_id}`: it was removed"))
        })??;
        let signed_out = || {
            CoreError::NoCredential(format!(
                "needs_signin: account `{account_id}`: {}",
                NoToken::SignedOut
            ))
        };
        let cred = cred.ok_or_else(signed_out)?;
        match pill_router_core::grok::token(cred.access_token.expose()) {
            Ok(token) => Ok((cred, token)),
            Err(NoToken::SignedOut) => Err(signed_out()),
            Err(e) => Err(CoreError::Invalid(format!("account `{account_id}`: {e}"))),
        }
    }

    /// Whether the CLI was asked about `token` too recently to be asked
    /// again: since `since`, by a call this one waited for; or a moment ago,
    /// and the token still counts.
    fn asked_already(
        &self,
        account_id: &str,
        token: &Token,
        refused: bool,
        since: Instant,
    ) -> bool {
        self.asked.lock().get(account_id).is_some_and(|a| {
            a.about.expose() == token.key.expose()
                && (a.refused || !refused)
                && (a.answered >= since
                    || !token.ends_by(Utc::now()) && a.answered.elapsed() < ASK_AGAIN_AFTER)
        })
    }

    /// A token that has not ended, asking the account's CLI for a new one when
    /// this one is about to end, or when xAI refused it (`refused`: the
    /// credential it was sent from). One such question at a time per account,
    /// and it runs to its end even if the caller leaves.
    ///
    /// The CLI may keep a token that still counts: that one is returned.
    async fn cli_token(
        &self,
        account_id: &str,
        refused: Option<&str>,
    ) -> CoreResult<OAuthCredential> {
        let since = Instant::now();
        let turn = self.lock_for(account_id).lock_owned().await;
        let (cred, token) = self.cli_sign_in(account_id)?;
        let due = match refused {
            Some(sent) => pill_router_core::grok::token(sent)
                .is_ok_and(|t| t.key.expose() == token.key.expose()),
            None => token.ends_by(Utc::now() + Duration::seconds(REFRESH_SKEW_SECS)),
        };
        let ask = self.cli.lock().clone();
        if !due {
            return still_counts(account_id, cred, &token, None);
        }
        let Some(ask) =
            ask.filter(|_| !self.asked_already(account_id, &token, refused.is_some(), since))
        else {
            return still_counts(account_id, cred, &token, None);
        };
        let (this, id, refused) = (self.clone(), account_id.to_string(), refused.is_some());
        run_to_end(turn, async move {
            let asked = ask(id.clone()).await;
            if configured(&this.config, &id) {
                this.asked.lock().insert(
                    id.clone(),
                    Asked {
                        about: token.key,
                        refused,
                        answered: Instant::now(),
                    },
                );
            }
            // Whatever the answer: what is in the file now decides.
            let (cred, token) = this.cli_sign_in(&id)?;
            still_counts(&id, cred, &token, asked.err())
        })
        .await
        .unwrap_or_else(|| {
            Err(CoreError::Invalid(format!(
                "renewing the token of account `{account_id}` ended unexpectedly"
            )))
        })
    }
}

/// Why the sign-in file in a Grok account's `home` gives no token though the
/// CLI is not signed out, if that is so: it cannot be read, or what it holds
/// is not for xAI's plan endpoint. Nothing of the file is in the answer.
pub fn unusable_sign_in(home: &Path) -> Option<NoToken> {
    match std::fs::read_to_string(home.join(crate::grok::CREDENTIAL_FILE)) {
        Ok(text) => pill_router_core::grok::token(&text)
            .err()
            .filter(|e| matches!(e, NoToken::Unusable(_))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(NoToken::Unusable("its sign-in file cannot be read")),
    }
}

/// `cred`, unless its `token` is known to have ended (`why`: what became of
/// asking the CLI for another).
fn still_counts(
    account_id: &str,
    cred: OAuthCredential,
    token: &Token,
    why: Option<CoreError>,
) -> CoreResult<OAuthCredential> {
    if !token.ends_by(Utc::now()) {
        if let Some(why) = why {
            tracing::warn!(account = account_id, error = %why, "the Grok CLI could not be asked to renew its token; using the one it has");
        }
        return Ok(cred);
    }
    let why = why.map(|e| format!(": {e}")).unwrap_or_default();
    Err(CoreError::Invalid(format!(
        "account `{account_id}`: its Grok token has ended and the Grok CLI did not renew it{why}"
    )))
}

fn needs_refresh(c: &OAuthCredential, now: DateTime<Utc>) -> bool {
    c.expires_at
        .is_some_and(|e| e <= now + Duration::seconds(REFRESH_SKEW_SECS))
}

#[async_trait]
impl CredentialRefresher for OAuthRefresher {
    async fn fresh(&self, account_id: &str) -> CoreResult<OAuthCredential> {
        let provider = self.provider_of(account_id)?;
        // Only a direct request asks for a Grok token.
        if provider == SubscriptionProvider::Grok {
            return self.cli_token(account_id, None).await;
        }
        let turn = self.lock_for(account_id).lock_owned().await;
        let cred = self.current(provider, account_id)?;
        // The harness owns its credential lifecycle.
        if !provider.renews_over_http() {
            return Ok(cred);
        }
        let now = Utc::now();
        if !needs_refresh(&cred, now) {
            return Ok(cred);
        }
        // Not yet expired and a live harness may rotate it: let it.
        if cred.expires_at.is_some_and(|e| e > now) && self.harness_live(account_id) {
            return Ok(cred);
        }
        self.refresh(turn, provider, account_id, cred).await
    }

    async fn refresh_after_unauthorized(
        &self,
        account_id: &str,
        rejected_access_token: &str,
    ) -> CoreResult<OAuthCredential> {
        let provider = self.provider_of(account_id)?;
        if provider == SubscriptionProvider::Grok {
            return self
                .cli_token(account_id, Some(rejected_access_token))
                .await;
        }
        let turn = self.lock_for(account_id).lock_owned().await;
        let cred = self.current(provider, account_id)?;
        if cred.access_token.expose() != rejected_access_token {
            // Someone else already rotated it while we waited.
            return Ok(cred);
        }
        if !provider.renews_over_http() {
            // Its auth state comes from its harness.
            return Err(CoreError::NoCredential(format!(
                "a {provider} credential is renewed by its own harness"
            )));
        }
        self.refresh(turn, provider, account_id, cred).await
    }

    fn forget(&self, account_id: &str) {
        self.asked.lock().remove(account_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::materialize_credential;
    use pill_router_core::MasterKey;

    fn setup() -> (tempfile::TempDir, Database, Vault) {
        let d = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        db.upsert_account("a1", SubscriptionProvider::ClaudeCode, "a1", "active")
            .unwrap();
        (d, db, Vault::new(MasterKey::generate()))
    }

    fn cred(at: &str, rt: &str, exp_h: i64) -> OAuthCredential {
        OAuthCredential {
            access_token: at.into(),
            refresh_token: Some(rt.into()),
            expires_at: Some(
                DateTime::parse_from_rfc3339("2030-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
                    + Duration::hours(exp_h),
            ),
            account_ref: Some("org".into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_new_credential_lifts_only_the_block_of_the_rejected_one() {
        let (_d, db, vault) = setup();
        let lifted = ("pending", None);
        for (status, last_error, rejected, after) in [
            ("needs_signin", Some("rejected"), Some("rejected"), lifted),
            // Blocked for something else since, for no given reason, or by
            // something no renewal was about.
            (
                "needs_signin",
                Some("no project"),
                Some("rejected"),
                ("needs_signin", Some("no project")),
            ),
            (
                "needs_signin",
                None,
                Some("rejected"),
                ("needs_signin", None),
            ),
            (
                "needs_signin",
                Some("rejected"),
                None,
                ("needs_signin", Some("rejected")),
            ),
            // Any other status is not that block, whatever its text.
            (
                "validation_required",
                Some("rejected"),
                Some("rejected"),
                ("validation_required", Some("rejected")),
            ),
            (
                "disabled",
                Some("rejected"),
                Some("rejected"),
                ("disabled", Some("rejected")),
            ),
        ] {
            db.set_account_status("a1", status, last_error).unwrap();
            if let Some(why) = rejected {
                db.set_account_meta("a1", META_RENEWAL_REJECTED, why)
                    .unwrap();
            }
            store_vault_credential(&db, &vault, "a1", &cred("at", "rt", 0)).unwrap();
            let case = format!("{status} {last_error:?} {rejected:?}");
            let a = db.get_account("a1").unwrap().unwrap();
            assert_eq!(
                (a.status.as_str(), a.last_error.as_deref()),
                after,
                "{case}"
            );
            let marker = db.account_meta("a1", META_RENEWAL_REJECTED).unwrap();
            assert_eq!(marker, None, "{case}");
        }
    }

    #[tokio::test]
    async fn work_that_panics_ends_as_none_and_frees_the_lock() {
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let turn = lock.clone().lock_owned().await;
        let ended: Option<()> = run_to_end(turn, async { panic!("boom") }).await;
        assert!(ended.is_none());
        assert!(lock.try_lock().is_ok());
        let turn = lock.clone().lock_owned().await;
        assert_eq!(run_to_end(turn, async { 7 }).await, Some(7));
        assert!(lock.try_lock().is_ok());
    }

    #[tokio::test]
    async fn work_runs_in_its_callers_span() {
        let _default = tracing::subscriber::set_default(tracing_subscriber::registry());
        let request = tracing::info_span!("request");
        let turn = Arc::new(tokio::sync::Mutex::new(())).lock_owned().await;
        let work = run_to_end(turn, async { tracing::Span::current().id() });
        let within = work.instrument(request.clone()).await.unwrap();
        assert!(within.is_some());
        assert_eq!(within, request.id());
    }

    /// A sign-in, a harness start's reconciliation and an account removal may
    /// each land at the very moment a refresh stores its answer. They take
    /// turns, so vault and home always end up with the same credential, and a
    /// removed account with none.
    #[test]
    fn whoever_writes_a_credential_beside_a_refresh_is_not_undone() {
        let provider = SubscriptionProvider::ClaudeCode;
        let cfg = pill_router_core::RouterConfig::parse(
            "[[accounts]]\nid = \"a1\"\nprovider = \"claude_code\"",
        )
        .unwrap();
        let account = cfg.account("a1").unwrap().clone();
        let config = ConfigStore::new(cfg, None).unwrap();
        let (d, db, vault) = setup();
        let vault = Arc::new(vault);
        let home = account_home(d.path(), provider, "a1");
        let settings = crate::signin::SigninSettings::default();
        let rf = OAuthRefresher::new(
            config.clone(),
            db.clone(),
            vault.clone(),
            d.path(),
            OutboundClient::new(crate::catalog_sync::CONNECT_TIMEOUT),
            settings.clone(),
        );
        let signin = crate::signin::SigninManager::new(
            config,
            db.clone(),
            vault.clone(),
            Arc::new(pill_router_core::routing::ModelPoolRouter::new(
                pill_router_core::system_clock(),
            )),
            d.path(),
            OutboundClient::new(crate::catalog_sync::CONNECT_TIMEOUT),
            settings,
            Default::default(),
        );
        for round in 0..200 {
            let (rotated, removed) = (round % 2 == 0, round % 4 >= 2);
            // Expires last: a half-written sign-in would lose to it.
            let old = cred("old-at", "old-rt", 12);
            db.upsert_account("a1", provider, "a1", "active").unwrap();
            store_vault_credential(&db, &vault, "a1", &old).unwrap();
            write_home(&db, provider, "a1", &home, &old, None).unwrap();
            if round % 8 >= 4 {
                // The reconciliation has a home copy to write.
                std::fs::remove_file(crate::harness::credential_path(provider, &home)).unwrap();
            }
            let answer = if rotated {
                Exchange::Fresh(cred("late-at", "late-rt", 9))
            } else {
                Exchange::Rejected("refused".into())
            };
            let new = cred("new-at", "new-rt", 8);
            let start = std::sync::Barrier::new(3);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    let _ = credential_writes("a1", || rf.settle(provider, "a1", &old, answer));
                });
                s.spawn(|| {
                    start.wait();
                    // A removal takes the home away once the row is gone; a
                    // harness never starts on a removed account.
                    if !removed {
                        reconcile_home_credential(&db, &vault, provider, "a1", &home).unwrap();
                    }
                });
                s.spawn(|| {
                    start.wait();
                    if removed {
                        credential_writes("a1", || db.delete_account("a1")).unwrap();
                        std::fs::remove_dir_all(&home).unwrap();
                    } else {
                        signin
                            .store_signed_in_again(&account, Some(&new), None)
                            .unwrap();
                    }
                });
            });
            let case = format!("round {round}, rotated {rotated}, removed {removed}");
            let v = load_vault_credential(&db, &vault, provider, "a1").unwrap();
            if removed {
                assert!(v.is_none(), "{case}");
                assert!(!home.exists(), "{case}");
                assert_eq!(db.account_meta("a1", META_HOME_WRITTEN).unwrap(), None);
                continue;
            }
            assert!(same_tokens(&v.unwrap(), &new), "{case}: vault");
            let (h, _) = read_home_credential(provider, &home).unwrap();
            assert!(same_tokens(&h, &new), "{case}: home");
            let status = db.get_account("a1").unwrap().unwrap().status;
            assert_eq!(status, "pending", "{case}");
        }
    }

    /// An Antigravity account `a1` with `old-at` in its vault and its home, and
    /// the manager that signs it in again.
    struct Antigravity {
        dir: tempfile::TempDir,
        db: Database,
        vault: Arc<Vault>,
        account: pill_router_core::config::AccountConfig,
        signin: crate::signin::SigninManager,
        home: PathBuf,
    }

    impl Antigravity {
        const PROVIDER: SubscriptionProvider = SubscriptionProvider::Antigravity;

        fn new() -> Self {
            let cfg = pill_router_core::RouterConfig::parse(
                "[[accounts]]\nid = \"a1\"\nprovider = \"antigravity\"",
            )
            .unwrap();
            let account = cfg.account("a1").unwrap().clone();
            let (dir, db, vault) = setup();
            let vault = Arc::new(vault);
            let signin = crate::signin::SigninManager::new(
                ConfigStore::new(cfg, None).unwrap(),
                db.clone(),
                vault.clone(),
                Arc::new(pill_router_core::routing::ModelPoolRouter::new(
                    pill_router_core::system_clock(),
                )),
                dir.path(),
                OutboundClient::new(crate::catalog_sync::CONNECT_TIMEOUT),
                crate::signin::SigninSettings::default(),
                Default::default(),
            );
            let home = account_home(dir.path(), Self::PROVIDER, "a1");
            let this = Self {
                dir,
                db,
                vault,
                account,
                signin,
                home,
            };
            this.start_over();
            this
        }

        fn start_over(&self) {
            assert!(self.home.starts_with(self.dir.path()));
            let old = cred("old-at", "old-rt", 12);
            self.db
                .upsert_account("a1", Self::PROVIDER, "a1", "active")
                .unwrap();
            self.db
                .delete_account_meta("a1", crate::antigravity_project::META_PROJECT_ID)
                .unwrap();
            store_vault_credential(&self.db, &self.vault, "a1", &old).unwrap();
            write_home(&self.db, Self::PROVIDER, "a1", &self.home, &old, None).unwrap();
        }

        fn sign_in_again(&self) {
            let new = cred("new-at", "new-rt", 8);
            self.signin
                .store_signed_in_again(&self.account, Some(&new), None)
                .unwrap();
        }

        fn merge_project(&self) {
            let db = Some(&self.db);
            futures::executor::block_on(crate::antigravity_project::persist_project(
                db, &self.home, "a1", "p-1",
            ))
            .unwrap();
        }

        /// The new sign-in in both copies, with the project beside it.
        fn assert_both_are_kept(&self, case: &str) {
            let new = cred("new-at", "new-rt", 8);
            let v = load_vault_credential(&self.db, &self.vault, Self::PROVIDER, "a1").unwrap();
            assert!(same_tokens(&v.unwrap(), &new), "{case}: vault");
            let (h, _) = read_home_credential(Self::PROVIDER, &self.home).unwrap();
            assert!(same_tokens(&h, &new), "{case}: home");
            let project = crate::antigravity_project::token_file_project(&self.home);
            assert_eq!(project.as_deref(), Some("p-1"), "{case}: project");
        }
    }

    /// A sign-in and a project merge at the same moment: the merge never puts
    /// back the credential it read before the sign-in wrote the new one.
    #[test]
    fn a_sign_in_beside_a_project_merge_is_kept() {
        let ag = Antigravity::new();
        for round in 0..200 {
            ag.start_over();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                s.spawn(|| {
                    start.wait();
                    ag.sign_in_again();
                });
                s.spawn(|| {
                    start.wait();
                    ag.merge_project();
                });
            });
            ag.assert_both_are_kept(&format!("round {round}"));
        }
    }

    #[test]
    fn a_project_merge_waits_for_its_turn() {
        let ag = Antigravity::new();
        let (merged, done) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            credential_writes("a1", || {
                s.spawn(|| {
                    ag.merge_project();
                    merged.send(()).unwrap();
                });
                // Only a merge that takes no turn can end in this time.
                let early = done.recv_timeout(std::time::Duration::from_millis(250));
                assert!(early.is_err(), "the merge did not wait");
                assert_eq!(
                    crate::antigravity_project::token_file_project(&ag.home),
                    None
                );
            });
        });
        done.recv().unwrap();
        ag.sign_in_again();
        ag.assert_both_are_kept("after its turn");
    }

    #[test]
    fn newer_home_credential_is_synced_back_not_overwritten() {
        let (d, db, vault) = setup();
        let p = SubscriptionProvider::ClaudeCode;
        store_vault_credential(&db, &vault, "a1", &cred("old-at", "old-rt", 0)).unwrap();
        // Harness rotated its tokens (later expiry) inside the home.
        materialize_credential(p, d.path(), &cred("new-at", "new-rt", 8)).unwrap();
        let eff = reconcile_home_credential(&db, &vault, p, "a1", d.path())
            .unwrap()
            .unwrap();
        assert_eq!(eff.access_token.expose(), "new-at");
        assert_eq!(eff.account_ref.as_deref(), Some("org"), "merged from vault");
        let v = load_vault_credential(&db, &vault, p, "a1")
            .unwrap()
            .unwrap();
        assert_eq!(v.refresh_token.unwrap().expose(), "new-rt");
        let (h, _) = read_home_credential(p, d.path()).unwrap();
        assert_eq!(h.access_token.expose(), "new-at", "home untouched");
    }

    #[test]
    fn older_or_missing_home_gets_the_vault_copy() {
        let (d, db, vault) = setup();
        let p = SubscriptionProvider::ClaudeCode;
        store_vault_credential(&db, &vault, "a1", &cred("vault-at", "vault-rt", 8)).unwrap();
        let eff = reconcile_home_credential(&db, &vault, p, "a1", d.path())
            .unwrap()
            .unwrap();
        assert_eq!(eff.access_token.expose(), "vault-at");
        assert_eq!(
            read_home_credential(p, d.path())
                .unwrap()
                .0
                .access_token
                .expose(),
            "vault-at"
        );
        // A stale home copy (earlier expiry) is replaced.
        materialize_credential(p, d.path(), &cred("stale-at", "stale-rt", -5)).unwrap();
        reconcile_home_credential(&db, &vault, p, "a1", d.path()).unwrap();
        assert_eq!(
            read_home_credential(p, d.path())
                .unwrap()
                .0
                .access_token
                .expose(),
            "vault-at"
        );
    }

    #[test]
    fn home_only_credential_is_adopted() {
        let (d, db, vault) = setup();
        let p = SubscriptionProvider::ClaudeCode;
        materialize_credential(p, d.path(), &cred("h-at", "h-rt", 1)).unwrap();
        reconcile_home_credential(&db, &vault, p, "a1", d.path()).unwrap();
        let v = load_vault_credential(&db, &vault, p, "a1")
            .unwrap()
            .unwrap();
        assert_eq!(v.access_token.expose(), "h-at");
    }

    /// Signed in from inside the harness, as the same workspace or another:
    /// the resets last known are only kept for the same one.
    #[test]
    fn another_workspaces_home_credential_drops_the_stored_resets() {
        for (adopted, stay) in [("org", true), ("org-2", false)] {
            let (d, db, vault) = setup();
            let p = SubscriptionProvider::Codex;
            store_vault_credential(&db, &vault, "a1", &cred("old-at", "old-rt", 0)).unwrap();
            // Without an expiry in the token, the later write is the newer.
            let before = (Utc::now() - Duration::hours(1)).to_rfc3339();
            db.set_account_meta("a1", META_VAULT_WRITTEN, &before)
                .unwrap();
            let list = serde_json::json!([{"id": "rc_1"}]);
            let grants = crate::pollers::parse_openai_credits("a1", &list).unwrap();
            db.save_grants("a1", &grants).unwrap();
            let new = OAuthCredential {
                account_ref: Some(adopted.into()),
                ..cred("new-at", "new-rt", 8)
            };
            materialize_credential(p, d.path(), &new).unwrap();
            let got = reconcile_home_credential(&db, &vault, p, "a1", d.path())
                .unwrap()
                .unwrap();
            assert_eq!(got.access_token.expose(), "new-at");
            assert_eq!(got.account_ref.as_deref(), Some(adopted));
            assert_eq!(db.list_grants().unwrap().len(), usize::from(stay));
        }
    }
}
