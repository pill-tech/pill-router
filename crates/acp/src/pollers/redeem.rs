//! Banked-reset grant redeemers.
//!
//! **Anthropic (Claude Code).** `POST {base}/api/organizations/{org_uuid}/reset_rate_limits`
//! with `{"program": "cedar_ember", "grant_id": <raw id>, "request_id": <request id>}`.
//! The organization uuid comes from `GET /api/oauth/profile` and is cached in
//! account meta. HTTP 200 `result`: `reset` / `already_used` -> redeemed;
//! `not_limited` / `ineligible` / `cooldown` -> rejected; `unavailable` (or
//! anything unknown) -> ambiguous.
//!
//! **OpenAI (Codex).** `POST {base}/backend-api/wham/rate-limit-reset-credits/consume`
//! (with `ChatGPT-Account-Id` when the workspace is known) and
//! `{"redeem_request_id": <uuid v5>, "credit_id": <raw id>}`. The UUID is
//! derived deterministically from (workspace/account, grant, request id) so a
//! retry is recognised upstream. HTTP 200 `code`: `reset` / `already_redeemed`
//! -> redeemed; `nothing_to_reset` / `no_credit` -> rejected; others -> ambiguous.
//!
//! **Transport mapping (both).** 408 / 409 / 425 / 429 / 5xx and transport
//! errors are *ambiguous*: the request may have been applied, so the caller
//! retries with the same request id (after re-polling). 404 / 405 / 501 mean
//! the endpoint is not available: rejected, and the provider enters a cooldown
//! so auto-consume does not keep hitting it. Other 4xx are rejected. A 401 / 403
//! triggers one credential refresh and a retry with the same request id.

use async_trait::async_trait;
use parking_lot::Mutex;
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{BankedGrant, GrantRedeemer, RedeemOutcome};
use pill_router_core::{
    ConfigStore, CredentialRefresher, Database, OAuthCredential, SubscriptionProvider, Vault,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    ANTHROPIC_OAUTH_BETA, META_ORG_REF, anthropic_user_agent, error_summary, raw_grant_id,
};
use crate::credentials::load_vault_credential;

pub const ANTHROPIC_PROFILE_PATH: &str = "/api/oauth/profile";
pub const OPENAI_REDEEM_PATH: &str = "/backend-api/wham/rate-limit-reset-credits/consume";
/// How long a provider whose redeem endpoint answered 404/405/501 is skipped.
pub const REDEEM_UNAVAILABLE_COOLDOWN: Duration = Duration::from_secs(6 * 3600);

pub fn anthropic_redeem_path(org_uuid: &str) -> String {
    format!("/api/organizations/{org_uuid}/reset_rate_limits")
}

/// Map an Anthropic `result` string.
pub fn map_anthropic_result(result: &str) -> RedeemOutcome {
    match result {
        "reset" | "already_used" => RedeemOutcome::Redeemed {
            detail: result.to_string(),
        },
        "not_limited" | "ineligible" | "cooldown" => RedeemOutcome::Rejected {
            reason: result.to_string(),
        },
        other => RedeemOutcome::Ambiguous {
            reason: format!("result `{other}`"),
        },
    }
}

/// Map an OpenAI `code` string.
pub fn map_openai_code(code: &str) -> RedeemOutcome {
    match code {
        "reset" | "already_redeemed" => RedeemOutcome::Redeemed {
            detail: code.to_string(),
        },
        "nothing_to_reset" | "no_credit" => RedeemOutcome::Rejected {
            reason: code.to_string(),
        },
        other => RedeemOutcome::Ambiguous {
            reason: format!("code `{other}`"),
        },
    }
}

/// Deterministic `redeem_request_id`: UUIDv5 over (workspace or account,
/// provider grant id, pill-router request id). The request id already encodes
/// `resets_left` and the retry ordinal (`rdm_{grant}_{resets_left}[_rN]`).
pub fn openai_redeem_request_id(workspace: &str, raw_grant: &str, request_id: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("pill-router:openai-redeem:{workspace}:{raw_grant}:{request_id}").as_bytes(),
    )
}

#[derive(Default)]
struct Cooldown(Mutex<Option<Instant>>);

impl Cooldown {
    fn active(&self) -> Option<Duration> {
        let g = self.0.lock();
        g.and_then(|until| until.checked_duration_since(Instant::now()))
    }
    fn trip(&self) {
        *self.0.lock() = Some(Instant::now() + REDEEM_UNAVAILABLE_COOLDOWN);
    }
}

enum Reply {
    Json(Value),
    Unauthorized,
    Outcome(RedeemOutcome),
}

async fn post(rb: reqwest::RequestBuilder, cooldown: &Cooldown) -> Reply {
    let resp = match rb.timeout(Duration::from_secs(60)).send().await {
        Ok(r) => r,
        Err(e) => {
            return Reply::Outcome(RedeemOutcome::Ambiguous {
                reason: format!("transport error: {e}"),
            });
        }
    };
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let summary = || format!("HTTP {status}: {}", error_summary(&body));
    match status {
        200..=299 => match serde_json::from_str::<Value>(&body) {
            Ok(v) => Reply::Json(v),
            Err(_) => Reply::Outcome(RedeemOutcome::Ambiguous {
                reason: format!("HTTP {status} with an unreadable body"),
            }),
        },
        401 | 403 => Reply::Unauthorized,
        404 | 405 | 501 => {
            cooldown.trip();
            Reply::Outcome(RedeemOutcome::Rejected {
                reason: format!("redeem endpoint unavailable ({}); cooling down", summary()),
            })
        }
        408 | 409 | 425 | 429 | 500..=599 => {
            Reply::Outcome(RedeemOutcome::Ambiguous { reason: summary() })
        }
        _ => Reply::Outcome(RedeemOutcome::Rejected { reason: summary() }),
    }
}

/// Shared credential access for redeemers (refresher first, vault fallback).
struct Creds {
    db: Database,
    vault: Arc<Vault>,
    refresher: Option<Arc<dyn CredentialRefresher>>,
}

impl Creds {
    async fn get(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
    ) -> Result<OAuthCredential, RedeemOutcome> {
        let reject = |reason: String| RedeemOutcome::Rejected { reason };
        if let Some(r) = &self.refresher {
            return r.fresh(account_id).await.map_err(|e| reject(e.to_string()));
        }
        match load_vault_credential(&self.db, &self.vault, provider, account_id) {
            Ok(Some(c)) => Ok(c),
            Ok(None) => Err(reject("account has no stored credential".into())),
            Err(e) => Err(reject(e.to_string())),
        }
    }

    async fn after_401(
        &self,
        account_id: &str,
        rejected: &OAuthCredential,
    ) -> Option<OAuthCredential> {
        let r = self.refresher.as_ref()?;
        r.refresh_after_unauthorized(account_id, rejected.access_token.expose())
            .await
            .ok()
    }
}

fn cooldown_outcome(left: Duration) -> RedeemOutcome {
    RedeemOutcome::Rejected {
        reason: format!(
            "redeem endpoint unavailable; cooling down for {}s",
            left.as_secs()
        ),
    }
}

pub struct AnthropicRedeemer {
    http: reqwest::Client,
    config: ConfigStore,
    creds: Creds,
    cooldown: Cooldown,
}

impl AnthropicRedeemer {
    pub fn new(
        http: reqwest::Client,
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
    ) -> Self {
        Self {
            http,
            config,
            creds: Creds {
                db,
                vault,
                refresher: None,
            },
            cooldown: Cooldown::default(),
        }
    }

    /// Refresh expiring / rejected tokens through `refresher`.
    pub fn with_refresher(mut self, refresher: Arc<dyn CredentialRefresher>) -> Self {
        self.creds.refresher = Some(refresher);
        self
    }

    fn base(&self) -> String {
        self.config
            .current()
            .pollers
            .anthropic_base_url
            .trim_end_matches('/')
            .to_string()
    }

    /// Organization uuid: account meta cache, else `GET /api/oauth/profile`.
    async fn org_uuid(&self, account_id: &str, cred: &OAuthCredential) -> Result<String, String> {
        if let Ok(Some(org)) = self.creds.db.account_meta(account_id, META_ORG_REF) {
            return Ok(org);
        }
        let resp = self
            .http
            .get(format!("{}{ANTHROPIC_PROFILE_PATH}", self.base()))
            .bearer_auth(cred.access_token.expose())
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
            .header(
                "user-agent",
                anthropic_user_agent(&self.config.current().pollers),
            )
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| format!("profile lookup failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("profile lookup failed (HTTP {})", resp.status()));
        }
        let v: Value = resp
            .json()
            .await
            .map_err(|_| "profile response was not JSON".to_string())?;
        let org = super::parse_anthropic_org_uuid(&v)
            .ok_or_else(|| "profile has no organization uuid".to_string())?;
        let _ = self
            .creds
            .db
            .set_account_meta(account_id, META_ORG_REF, &org);
        Ok(org)
    }

    async fn attempt(
        &self,
        cred: &OAuthCredential,
        org: &str,
        raw_grant: &str,
        request_id: &str,
    ) -> Reply {
        let rb = self
            .http
            .post(format!("{}{}", self.base(), anthropic_redeem_path(org)))
            .bearer_auth(cred.access_token.expose())
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
            .header(
                "user-agent",
                anthropic_user_agent(&self.config.current().pollers),
            )
            .header("idempotency-key", request_id)
            .json(&json!({
                "program": "cedar_ember",
                "grant_id": raw_grant,
                "request_id": request_id,
            }));
        post(rb, &self.cooldown).await
    }
}

fn anthropic_reply(v: &Value) -> RedeemOutcome {
    match v.get("result").and_then(Value::as_str) {
        Some(r) => map_anthropic_result(r),
        None => RedeemOutcome::Ambiguous {
            reason: "HTTP 200 without a result".into(),
        },
    }
}

#[async_trait]
impl GrantRedeemer for AnthropicRedeemer {
    async fn redeem(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        request_id: &str,
    ) -> RedeemOutcome {
        if let Some(left) = self.cooldown.active() {
            return cooldown_outcome(left);
        }
        let cred = match self.creds.get(account.provider, &account.id).await {
            Ok(c) => c,
            Err(o) => return o,
        };
        let org = match self.org_uuid(&account.id, &cred).await {
            Ok(o) => o,
            Err(reason) => return RedeemOutcome::Rejected { reason },
        };
        let raw = raw_grant_id(&account.id, &grant.id);
        let reply = match self.attempt(&cred, &org, raw, request_id).await {
            Reply::Unauthorized => match self.creds.after_401(&account.id, &cred).await {
                Some(fresh) => self.attempt(&fresh, &org, raw, request_id).await,
                None => Reply::Unauthorized,
            },
            r => r,
        };
        match reply {
            Reply::Json(v) => anthropic_reply(&v),
            Reply::Outcome(o) => o,
            Reply::Unauthorized => RedeemOutcome::Rejected {
                reason: "credential rejected (HTTP 401/403)".into(),
            },
        }
    }
}

pub struct OpenAiRedeemer {
    http: reqwest::Client,
    config: ConfigStore,
    creds: Creds,
    cooldown: Cooldown,
}

impl OpenAiRedeemer {
    pub fn new(
        http: reqwest::Client,
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
    ) -> Self {
        Self {
            http,
            config,
            creds: Creds {
                db,
                vault,
                refresher: None,
            },
            cooldown: Cooldown::default(),
        }
    }

    pub fn with_refresher(mut self, refresher: Arc<dyn CredentialRefresher>) -> Self {
        self.creds.refresher = Some(refresher);
        self
    }

    async fn attempt(
        &self,
        cred: &OAuthCredential,
        workspace: &str,
        raw_grant: &str,
        request_id: &str,
    ) -> Reply {
        let base = self
            .config
            .current()
            .pollers
            .openai_base_url
            .trim_end_matches('/')
            .to_string();
        let redeem_id = openai_redeem_request_id(workspace, raw_grant, request_id);
        let mut rb = self
            .http
            .post(format!("{base}{OPENAI_REDEEM_PATH}"))
            .bearer_auth(cred.access_token.expose())
            .header("idempotency-key", redeem_id.to_string())
            .json(&json!({
                "redeem_request_id": redeem_id.to_string(),
                "credit_id": raw_grant,
            }));
        if let Some(acct) = &cred.account_ref {
            rb = rb.header("ChatGPT-Account-Id", acct);
        }
        post(rb, &self.cooldown).await
    }
}

fn openai_reply(v: &Value) -> RedeemOutcome {
    match v.get("code").and_then(Value::as_str) {
        Some(c) => map_openai_code(c),
        None => RedeemOutcome::Ambiguous {
            reason: "HTTP 200 without a code".into(),
        },
    }
}

#[async_trait]
impl GrantRedeemer for OpenAiRedeemer {
    async fn redeem(
        &self,
        account: &AccountConfig,
        grant: &BankedGrant,
        request_id: &str,
    ) -> RedeemOutcome {
        if let Some(left) = self.cooldown.active() {
            return cooldown_outcome(left);
        }
        let cred = match self.creds.get(account.provider, &account.id).await {
            Ok(c) => c,
            Err(o) => return o,
        };
        let workspace = cred
            .account_ref
            .clone()
            .unwrap_or_else(|| account.id.clone());
        let raw = raw_grant_id(&account.id, &grant.id);
        let reply = match self.attempt(&cred, &workspace, raw, request_id).await {
            Reply::Unauthorized => match self.creds.after_401(&account.id, &cred).await {
                Some(fresh) => self.attempt(&fresh, &workspace, raw, request_id).await,
                None => Reply::Unauthorized,
            },
            r => r,
        };
        match reply {
            Reply::Json(v) => openai_reply(&v),
            Reply::Outcome(o) => o,
            Reply::Unauthorized => RedeemOutcome::Rejected {
                reason: "credential rejected (HTTP 401/403)".into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_mappings() {
        for r in ["reset", "already_used"] {
            assert!(matches!(
                map_anthropic_result(r),
                RedeemOutcome::Redeemed { .. }
            ));
        }
        for r in ["not_limited", "ineligible", "cooldown"] {
            assert!(matches!(
                map_anthropic_result(r),
                RedeemOutcome::Rejected { .. }
            ));
        }
        for r in ["unavailable", "weird"] {
            assert!(matches!(
                map_anthropic_result(r),
                RedeemOutcome::Ambiguous { .. }
            ));
        }
        for c in ["reset", "already_redeemed"] {
            assert!(matches!(map_openai_code(c), RedeemOutcome::Redeemed { .. }));
        }
        for c in ["nothing_to_reset", "no_credit"] {
            assert!(matches!(map_openai_code(c), RedeemOutcome::Rejected { .. }));
        }
        assert!(matches!(
            map_openai_code("x"),
            RedeemOutcome::Ambiguous { .. }
        ));
    }

    #[test]
    fn openai_request_id_is_deterministic_v5() {
        let a = openai_redeem_request_id("ws", "rc_1", "rdm_cx:rc_1_1");
        let b = openai_redeem_request_id("ws", "rc_1", "rdm_cx:rc_1_1");
        assert_eq!(a, b);
        assert_eq!(a.get_version_num(), 5);
        assert_ne!(a, openai_redeem_request_id("ws2", "rc_1", "rdm_cx:rc_1_1"));
        assert_ne!(a, openai_redeem_request_id("ws", "rc_1", "rdm_cx:rc_1_0"));
    }
}
