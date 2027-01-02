//! Credential envelope stored (sealed) in the vault for subscription accounts,
//! plus the caller identity attached to data-plane requests.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{CoreError, CoreResult};
use crate::secret::SecretString;

/// Account meta key: when pill-router last sealed a credential into the vault.
pub const META_VAULT_WRITTEN: &str = "cred_vault_written_at";

/// OAuth / device sign-in result. Every token field is a [`SecretString`], so
/// `Debug` and `Serialize` are redacted. Use [`OAuthCredential::to_secret`] to
/// produce the plaintext JSON that gets sealed in the vault.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct OAuthCredential {
    pub access_token: SecretString,
    pub refresh_token: Option<SecretString>,
    pub id_token: Option<SecretString>,
    pub expires_at: Option<DateTime<Utc>>,
    /// Provider-side account/org reference (non-secret, e.g. ChatGPT account id).
    pub account_ref: Option<String>,
    /// Plan tier reported by the provider profile, when known.
    pub plan_tier: Option<String>,
    /// OAuth scopes the provider actually granted (the token response's
    /// space-separated `scope`), when known. Harness credential files that
    /// carry scopes are written from this.
    pub scopes: Option<Vec<String>>,
    /// The signed-in identity's email (non-secret operator metadata), when
    /// the provider shared it at sign-in. Absent in older vault entries.
    pub email: Option<String>,
    /// When the sign-in itself ends, if the answer or the file this was read
    /// from says so (Claude Code). Not sealed: what is known of it is in the
    /// account meta (see [`crate::login_end`]).
    pub login_ends_at: Option<DateTime<Utc>>,
}

impl OAuthCredential {
    pub fn expired_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|e| now >= e)
    }

    /// Plaintext JSON for sealing. Only ever passed straight into `Vault::seal`.
    pub fn to_secret(&self) -> SecretString {
        let mut v = json!({
            "access_token": self.access_token.expose(),
            "refresh_token": self.refresh_token.as_ref().map(|s| s.expose().to_string()),
            "id_token": self.id_token.as_ref().map(|s| s.expose().to_string()),
            "expires_at": self.expires_at,
            "account_ref": self.account_ref,
            "plan_tier": self.plan_tier,
        });
        if let Some(scopes) = &self.scopes {
            v["scopes"] = json!(scopes);
        }
        if let Some(email) = &self.email {
            v["email"] = json!(email);
        }
        SecretString::new(v.to_string())
    }

    pub fn from_secret(secret: &SecretString) -> CoreResult<Self> {
        let v: Value = serde_json::from_str(secret.expose())
            .map_err(|_| CoreError::Vault("stored credential is not valid JSON".into()))?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        Ok(Self {
            access_token: SecretString::new(
                s("access_token")
                    .ok_or_else(|| CoreError::Vault("credential missing access_token".into()))?,
            ),
            refresh_token: s("refresh_token").map(SecretString::new),
            id_token: s("id_token").map(SecretString::new),
            expires_at: v
                .get("expires_at")
                .and_then(|x| serde_json::from_value(x.clone()).ok()),
            account_ref: s("account_ref"),
            plan_tier: s("plan_tier"),
            scopes: v.get("scopes").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            }),
            email: s("email").filter(|e| !e.trim().is_empty()),
            login_ends_at: None,
        })
    }

    /// Parse an OAuth `scope` response field (space-separated) into a list.
    /// `None` when absent or empty.
    pub fn parse_scope(scope: Option<&str>) -> Option<Vec<String>> {
        let v: Vec<String> = scope?
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        (!v.is_empty()).then_some(v)
    }
}

/// Single-flight OAuth token refresher (implemented by the ACP crate).
///
/// Executors and pollers call [`CredentialRefresher::fresh`] before using an
/// account token, and [`CredentialRefresher::refresh_after_unauthorized`] after
/// a `401`. Implementations refresh via `grant_type=refresh_token` at most once
/// per account at a time, persist rotated tokens to the vault, and only report
/// `needs_signin` when refresh is impossible.
///
/// A caller may be dropped at any time (a client that hangs up, a deadline)
/// and needs no task of its own around the call: once an exchange is sent, its
/// result is stored anyway, and a caller dropped while it waits for its turn
/// sends nothing.
#[async_trait::async_trait]
pub trait CredentialRefresher: Send + Sync {
    /// A usable credential, refreshed first when it is expired or about to be.
    /// [`CoreError::NoCredential`](crate::CoreError::NoCredential) when there
    /// is none until the account signs in; other errors may pass.
    async fn fresh(&self, account_id: &str) -> CoreResult<OAuthCredential>;
    /// Force a refresh because the provider rejected `rejected_access_token`.
    /// If another caller already rotated it, the newer credential is returned
    /// without a second refresh.
    async fn refresh_after_unauthorized(
        &self,
        account_id: &str,
        rejected_access_token: &str,
    ) -> CoreResult<OAuthCredential>;
    /// Drop what is remembered of an account that was removed.
    fn forget(&self, _account_id: &str) {}
}

/// Per-caller admission hook for ACP prompts, implemented by the server's
/// data-plane auth layer and called by the ACP router for every prompt
/// (HTTP `/acp` and each WebSocket `session/prompt`). Enforces the caller's
/// model allowlist, per-key rate limit and monthly cap.
pub trait CallerPolicy: Send + Sync {
    /// `Err(message)` rejects the prompt.
    fn admit_prompt(&self, caller: &CallerIdentity, model: &str) -> Result<(), String>;
}

/// Identity of a data-plane caller, inserted as a request extension by the
/// server's API auth middleware (absent / default when auth is off).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CallerIdentity {
    pub api_key_id: Option<String>,
    /// Empty = all models allowed.
    pub allowed_models: Vec<String>,
    /// Private/unlogged request: signatures go to the private namespace and
    /// prompts are never captured.
    pub private: bool,
}

impl CallerIdentity {
    pub fn allows(&self, model: &str) -> bool {
        self.allowed_models.is_empty() || self.allowed_models.iter().any(|m| m == model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_roundtrip_and_redaction() {
        let c = OAuthCredential {
            access_token: "at-secret-1".into(),
            refresh_token: Some("rt-secret-2".into()),
            id_token: None,
            expires_at: Some(Utc::now()),
            account_ref: Some("org-1".into()),
            plan_tier: Some("max_20x".into()),
            scopes: Some(vec!["user:inference".into(), "user:profile".into()]),
            email: None,
            login_ends_at: None,
        };
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("at-secret-1") && !dbg.contains("rt-secret-2"));
        let back = OAuthCredential::from_secret(&c.to_secret()).unwrap();
        assert_eq!(back.access_token.expose(), "at-secret-1");
        assert_eq!(back.refresh_token.unwrap().expose(), "rt-secret-2");
        assert_eq!(back.account_ref.as_deref(), Some("org-1"));
        assert_eq!(
            back.scopes.as_deref(),
            Some(&["user:inference".to_string(), "user:profile".to_string()][..])
        );
        // Older vault entries have no scopes.
        let none = OAuthCredential {
            access_token: "a".into(),
            ..Default::default()
        };
        assert!(!none.to_secret().expose().contains("scopes"));
        assert_eq!(
            OAuthCredential::from_secret(&none.to_secret())
                .unwrap()
                .scopes,
            None
        );
    }

    #[test]
    fn email_roundtrips_and_older_entries_have_none() {
        let c = OAuthCredential {
            access_token: "a".into(),
            email: Some("person@example.invalid".into()),
            ..Default::default()
        };
        let back = OAuthCredential::from_secret(&c.to_secret()).unwrap();
        assert_eq!(back.email.as_deref(), Some("person@example.invalid"));
        let none = OAuthCredential {
            access_token: "a".into(),
            ..Default::default()
        };
        assert!(!none.to_secret().expose().contains("email"));
        let old = SecretString::new(r#"{"access_token":"a","account_ref":"r"}"#.to_string());
        assert_eq!(OAuthCredential::from_secret(&old).unwrap().email, None);
        let blank = SecretString::new(r#"{"access_token":"a","email":"  "}"#.to_string());
        assert_eq!(OAuthCredential::from_secret(&blank).unwrap().email, None);
    }

    /// The build before this field reads what is sealed.
    #[test]
    fn the_end_of_the_login_is_not_sealed() {
        let c = OAuthCredential {
            access_token: "a".into(),
            ..Default::default()
        };
        let dated = OAuthCredential {
            login_ends_at: Some(Utc::now()),
            ..c.clone()
        };
        assert_eq!(dated.to_secret().expose(), c.to_secret().expose());
    }

    #[test]
    fn parse_scope_splits_whitespace() {
        assert_eq!(
            OAuthCredential::parse_scope(Some(" a  b\tc ")),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
        assert_eq!(OAuthCredential::parse_scope(Some("  ")), None);
        assert_eq!(OAuthCredential::parse_scope(None), None);
    }

    #[test]
    fn caller_allowlist() {
        let c = CallerIdentity {
            allowed_models: vec!["a".into()],
            ..Default::default()
        };
        assert!(c.allows("a") && !c.allows("b"));
        assert!(CallerIdentity::default().allows("anything"));
    }
}
