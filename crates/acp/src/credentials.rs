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
//! without the caller (see [`run_to_end`]).
//!
//! Antigravity and Muse are strictly ACP-only: the refresher never contacts an
//! OAuth token endpoint for them and never marks them `needs_signin` (their
//! harness rotates its own credential and reports auth state over ACP). The
//! one exception lives in the harness manager, which renews an expired
//! Antigravity access token right before spawning its harness (see
//! `HarnessManager::child`).
//!
//! A refresh rejected with `invalid_grant` first re-reads the harness home: a
//! harness that rotated the single-use refresh token on disk wins the race,
//! and its newer credential is synced into the vault instead of flagging the
//! account. While a harness process is live for an account, proactive
//! (pre-expiry) refresh is skipped so the harness rotates it.

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use pill_router_core::{
    ConfigStore, CoreError, CoreResult, CredentialRefresher, Database, OAuthCredential,
    SecretString, SubscriptionProvider, Vault,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::harness::{account_home, materialize_credential_with, read_home_credential};
use crate::signin::{SigninEndpoints, SigninSettingsSource, TokenFormat};

/// Account meta key: when pill-router last sealed a credential into the vault.
pub const META_VAULT_WRITTEN: &str = "cred_vault_written_at";
/// Account meta key: mtime of the credential file pill-router last wrote into the home.
pub const META_HOME_WRITTEN: &str = "cred_home_written_at";
/// Account meta key: the token endpoint rejected pill-router's own renewal of
/// the stored credential (the value is the reason). Quota probes skip the
/// account while it is set; storing any new credential (a sign-in, a
/// successful renewal, a harness-rotated token) clears it.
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

/// Decrypt an account's vault credential (Muse stores the CLI file verbatim).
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

/// Seal `cred` into the vault and record when it was written. A new
/// credential also lifts an earlier renewal rejection
/// ([`META_RENEWAL_REJECTED`]): that verdict was about the replaced one.
pub fn store_vault_credential(
    db: &Database,
    vault: &Vault,
    account_id: &str,
    cred: &OAuthCredential,
) -> CoreResult<()> {
    db.set_account_credential(vault, account_id, &cred.to_secret(), cred.expires_at)?;
    db.set_account_meta(account_id, META_VAULT_WRITTEN, &Utc::now().to_rfc3339())?;
    db.delete_account_meta(account_id, META_RENEWAL_REJECTED)?;
    Ok(())
}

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
    let v = load_vault_credential(db, vault, provider, account_id)?;
    let h = read_home_credential(provider, home);
    match (v, h) {
        (None, None) => Ok(None),
        (None, Some((h, _))) => {
            // Signed in from inside the harness: adopt it.
            store_vault_credential(db, vault, account_id, &h)?;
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
                Ok(Some(merged))
            } else {
                write_home(db, provider, account_id, home, &v, oauth)?;
                Ok(Some(v))
            }
        }
    }
}

/// Whether a harness process is currently live for an account id.
pub type LiveHarnessProbe = Arc<dyn Fn(&str) -> bool + Send + Sync>;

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
    let task = tokio::spawn(async move {
        let _turn = turn;
        work.await
    });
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
    http: reqwest::Client,
    settings: SigninSettingsSource,
    locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    live: Arc<Mutex<Option<LiveHarnessProbe>>>,
}

impl OAuthRefresher {
    pub fn new(
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
        data_dir: impl Into<PathBuf>,
        http: reqwest::Client,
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
        }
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
    /// it into the vault and return it.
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
        match reconcile_home_credential_with(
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
            CoreError::Invalid(format!(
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
    }

    async fn exchange(
        &self,
        provider: SubscriptionProvider,
        old: &OAuthCredential,
    ) -> CoreResult<Exchange> {
        if !provider.supports_http_oauth() {
            return Err(CoreError::Compliance(format!(
                "{provider} is ACP-only; its credential is never refreshed over HTTP"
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
            .post(&ep.token_url)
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
            .map_err(|e| CoreError::Invalid(format!("token refresh failed: {e}")))?;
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
        Ok(Exchange::Fresh(OAuthCredential {
            access_token: SecretString::new(access),
            // Providers that do not rotate refresh tokens omit them.
            refresh_token: s("refresh_token")
                .map(SecretString::new)
                .or_else(|| old.refresh_token.clone()),
            id_token: s("id_token")
                .map(SecretString::new)
                .or_else(|| old.id_token.clone()),
            expires_at: crate::util::num(v.get("expires_in"))
                .map(|secs| Utc::now() + Duration::seconds(secs as i64)),
            account_ref: old.account_ref.clone(),
            plan_tier: old.plan_tier.clone(),
            // A refresh response may narrow the grant; otherwise keep what we had.
            scopes: OAuthCredential::parse_scope(v.get("scope").and_then(Value::as_str))
                .or_else(|| old.scopes.clone()),
            email: old.email.clone(),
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
        let fresh = match self.exchange(provider, old).await? {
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
                return Err(CoreError::Invalid(format!(
                    "needs_signin: account `{account_id}`: {why}"
                )));
            }
        };
        // Persist before anyone can use the rotated token.
        store_vault_credential(&self.db, &self.vault, account_id, &fresh)?;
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

fn needs_refresh(c: &OAuthCredential, now: DateTime<Utc>) -> bool {
    c.expires_at
        .is_some_and(|e| e <= now + Duration::seconds(REFRESH_SKEW_SECS))
}

#[async_trait]
impl CredentialRefresher for OAuthRefresher {
    async fn fresh(&self, account_id: &str) -> CoreResult<OAuthCredential> {
        let provider = self.provider_of(account_id)?;
        let turn = self.lock_for(account_id).lock_owned().await;
        let cred = self.current(provider, account_id)?;
        // ACP-only providers: the harness owns its credential lifecycle.
        if !provider.supports_http_oauth() {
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
        let turn = self.lock_for(account_id).lock_owned().await;
        let cred = self.current(provider, account_id)?;
        if cred.access_token.expose() != rejected_access_token {
            // Someone else already rotated it while we waited.
            return Ok(cred);
        }
        if !provider.supports_http_oauth() {
            // Auth state of ACP-only providers comes from their harness.
            return Err(CoreError::Invalid(format!(
                "{provider} is ACP-only; its harness refreshes its own credential"
            )));
        }
        self.refresh(turn, provider, account_id, cred).await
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
}
