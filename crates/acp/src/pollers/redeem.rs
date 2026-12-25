//! Banked-reset grant redeemers.
//!
//! **Anthropic (Claude Code).** `POST {base}/api/organizations/{org_uuid}/reset_rate_limits`
//! with `{"program": "cedar_ember", "grant_id": <raw id>, "request_id": <wire id>}`
//! and the same wire id as `idempotency-key`. Anthropic only accepts a
//! `request_id` matching `^[A-Za-z0-9_-]+$`, so the wire id is
//! `rdm_<uuid v5>`, derived deterministically from (organization, grant,
//! pill-router request id): internal ids (which hold `:`) never reach the
//! wire, and a retry with the same request id sends the same wire id.
//! The organization uuid comes from `GET /api/oauth/profile` and is cached in
//! account meta. HTTP 200 `result`: `reset` / `already_used` -> redeemed;
//! `not_limited` / `cooldown` -> rejected; `ineligible` -> refused;
//! `unavailable` (or anything unknown) -> ambiguous.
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
//! the endpoint is not available: *refused*, and the provider enters a cooldown
//! so auto-consume does not keep hitting it. Other 4xx are refused too. A
//! 401 / 403 triggers one credential refresh and a retry with the same request
//! id; a 403 that stays is refused, a 401 that stays is *not sent*.
//!
//! **Not sent (both).** Whatever fails before the request: the credential,
//! its refresh, the organization lookup, or an endpoint that cools down. When
//! there is no credential, its refresh is refused, or the provider answers 401
//! to a fresh one, the reason says that the account needs to be signed in again
//! ([`sign_in_needed_detail`]).
//!
//! Refused and not sent alike redeemed nothing now, but an earlier attempt
//! under this request id may have been applied. Only a `result` or `code` that
//! says no judges the request id, so only that is *rejected*. `ineligible` does
//! not: it speaks of the account as it is now.

use async_trait::async_trait;
use parking_lot::Mutex;
use pill_router_core::config::AccountConfig;
use pill_router_core::grants::{
    BankedGrant, GrantRedeemer, RedeemOutcome, not_sent_detail, sign_in_needed_detail,
};
use pill_router_core::netguard::{Destination, OutboundClient, Refusal, error_text};
use pill_router_core::routing::OrgBoard;
use pill_router_core::{
    ConfigStore, CoreError, CredentialRefresher, Database, OAuthCredential, SubscriptionProvider,
    Vault,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    ANTHROPIC_OAUTH_BETA, META_ORG_REF, anthropic_user_agent, error_summary, raw_grant_id,
};
use crate::credentials::load_vault_credential;
use crate::removal::unless_removed;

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
        "not_limited" | "cooldown" => RedeemOutcome::Rejected {
            reason: result.to_string(),
        },
        // The account's state now, whatever became of an earlier try.
        "ineligible" => RedeemOutcome::Refused {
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

/// Anthropic wire `request_id` (also the `idempotency-key`): `rdm_` plus a
/// UUIDv5 over (organization uuid, provider grant id, pill-router request id),
/// NUL-separated so no delimiter shift collides. Always 40 ASCII bytes in
/// `[A-Za-z0-9_-]`, as Anthropic requires, and carries no account id.
pub fn anthropic_redeem_request_id(org_uuid: &str, raw_grant: &str, request_id: &str) -> String {
    let id = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("pill-router:anthropic-redeem:{org_uuid}\0{raw_grant}\0{request_id}").as_bytes(),
    );
    format!("rdm_{id}")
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
    /// 401 or 403.
    Unauthorized(u16),
    Outcome(RedeemOutcome),
}

/// A redemption that failed before it was sent (see the module docs).
fn not_sent(why: impl std::fmt::Display) -> RedeemOutcome {
    RedeemOutcome::NotSent {
        reason: not_sent_detail(why),
    }
}

/// [`not_sent`], because the account needs to be signed in again.
fn sign_in_needed(why: impl std::fmt::Display) -> RedeemOutcome {
    RedeemOutcome::NotSent {
        reason: sign_in_needed_detail(why),
    }
}

/// What failing to get a credential makes of a redemption.
fn no_credential(e: CoreError) -> RedeemOutcome {
    match e {
        CoreError::NoCredential(_) => sign_in_needed(e),
        e => not_sent(e),
    }
}

/// What a 401 or 403 that no fresh credential helped makes of a redemption.
fn unauthorized(status: u16) -> RedeemOutcome {
    let reason = format!("credential rejected (HTTP {status})");
    match status {
        401 => sign_in_needed(reason),
        _ => RedeemOutcome::Refused { reason },
    }
}

async fn post(rb: reqwest::RequestBuilder, cooldown: &Cooldown) -> Reply {
    let resp = match rb.timeout(Duration::from_secs(60)).send().await {
        Ok(r) => r,
        Err(e) => {
            return Reply::Outcome(match Refusal::find(&e) {
                Some(why) => not_sent(why),
                None => RedeemOutcome::Ambiguous {
                    reason: format!("transport error: {}", error_text(e)),
                },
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
        401 | 403 => Reply::Unauthorized(status),
        404 | 405 | 501 => {
            cooldown.trip();
            Reply::Outcome(RedeemOutcome::Refused {
                reason: format!("redeem endpoint unavailable ({}); cooling down", summary()),
            })
        }
        408 | 409 | 425 | 429 | 500..=599 => {
            Reply::Outcome(RedeemOutcome::Ambiguous { reason: summary() })
        }
        _ => Reply::Outcome(RedeemOutcome::Refused { reason: summary() }),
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
        if let Some(r) = &self.refresher {
            return r.fresh(account_id).await.map_err(no_credential);
        }
        match load_vault_credential(&self.db, &self.vault, provider, account_id) {
            Ok(Some(c)) => Ok(c),
            Ok(None) => Err(sign_in_needed("account has no stored credential")),
            Err(e) => Err(no_credential(e)),
        }
    }

    /// The credential to try again with after `status`, a 401 or 403, else
    /// what the redemption ends as.
    async fn after_unauthorized(
        &self,
        account_id: &str,
        rejected: &OAuthCredential,
        status: u16,
    ) -> Result<OAuthCredential, RedeemOutcome> {
        let Some(r) = &self.refresher else {
            return Err(unauthorized(status));
        };
        r.refresh_after_unauthorized(account_id, rejected.access_token.expose())
            .await
            .map_err(no_credential)
    }
}

fn cooldown_outcome(left: Duration) -> RedeemOutcome {
    not_sent(format!(
        "redeem endpoint unavailable; cooling down for {}s",
        left.as_secs()
    ))
}

pub struct AnthropicRedeemer {
    http: OutboundClient,
    config: ConfigStore,
    creds: Creds,
    cooldown: Cooldown,
    /// The router's organization board, kept in step with the cached
    /// organization id.
    orgs: Option<Arc<OrgBoard>>,
}

impl AnthropicRedeemer {
    pub fn new(http: OutboundClient, config: ConfigStore, db: Database, vault: Arc<Vault>) -> Self {
        Self {
            http,
            config,
            creds: Creds {
                db,
                vault,
                refresher: None,
            },
            cooldown: Cooldown::default(),
            orgs: None,
        }
    }

    /// Refresh expiring / rejected tokens through `refresher`.
    pub fn with_refresher(mut self, refresher: Arc<dyn CredentialRefresher>) -> Self {
        self.creds.refresher = Some(refresher);
        self
    }

    /// Record organization ids found by profile lookups on `orgs` too.
    pub fn with_orgs(mut self, orgs: Arc<OrgBoard>) -> Self {
        self.orgs = Some(orgs);
        self
    }

    fn base(&self) -> Result<String, String> {
        let cfg = self.config.current();
        let base = cfg.pollers.anthropic_base().map_err(|e| e.to_string())?;
        Ok(base.to_string())
    }

    /// Organization uuid: account meta cache, else `GET /api/oauth/profile`.
    async fn org_uuid(
        &self,
        account_id: &str,
        cred: &OAuthCredential,
    ) -> Result<String, RedeemOutcome> {
        if let Ok(Some(org)) = self.creds.db.account_meta(account_id, META_ORG_REF) {
            return Ok(org);
        }
        let resp = self
            .http
            .get(
                Destination::Account,
                format!("{}{ANTHROPIC_PROFILE_PATH}", self.base().map_err(not_sent)?),
            )
            .map_err(|why| not_sent(format!("profile lookup refused: {why}")))?
            .bearer_auth(cred.access_token.expose())
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
            .header(
                "user-agent",
                anthropic_user_agent(&self.config.current().pollers),
            )
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| not_sent(format!("profile lookup failed: {}", error_text(e))))?;
        if !resp.status().is_success() {
            let reason = format!("profile lookup failed (HTTP {})", resp.status());
            return Err(not_sent(reason));
        }
        let v: Value = resp
            .json()
            .await
            .map_err(|_| not_sent("profile response was not JSON"))?;
        let org = super::parse_anthropic_org_uuid(&v)
            .ok_or_else(|| not_sent("profile has no organization uuid"))?;
        unless_removed(&self.config, account_id, |_| {
            let _ = self
                .creds
                .db
                .set_account_meta(account_id, META_ORG_REF, &org);
            if let Some(orgs) = &self.orgs {
                orgs.set(account_id, org.as_str());
            }
        });
        Ok(org)
    }

    async fn attempt(
        &self,
        cred: &OAuthCredential,
        org: &str,
        raw_grant: &str,
        request_id: &str,
    ) -> Reply {
        let wire_id = anthropic_redeem_request_id(org, raw_grant, request_id);
        let built = self.base().and_then(|base| {
            let url = format!("{base}{}", anthropic_redeem_path(org));
            self.http
                .post(Destination::Account, url)
                .map_err(|why| why.to_string())
        });
        let rb = match built {
            Ok(rb) => rb,
            Err(why) => return Reply::Outcome(not_sent(why)),
        };
        let rb = rb
            .bearer_auth(cred.access_token.expose())
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
            .header(
                "user-agent",
                anthropic_user_agent(&self.config.current().pollers),
            )
            .header("idempotency-key", &wire_id)
            .json(&json!({
                "program": "cedar_ember",
                "grant_id": raw_grant,
                "request_id": &wire_id,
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
    fn cooling_down(&self) -> Option<Duration> {
        self.cooldown.active()
    }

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
            Err(o) => return o,
        };
        let raw = raw_grant_id(&account.id, &grant.id);
        let reply = match self.attempt(&cred, &org, raw, request_id).await {
            Reply::Unauthorized(status) => {
                let fresh = self.creds.after_unauthorized(&account.id, &cred, status);
                match fresh.await {
                    Ok(fresh) => self.attempt(&fresh, &org, raw, request_id).await,
                    Err(o) => return o,
                }
            }
            r => r,
        };
        match reply {
            Reply::Json(v) => anthropic_reply(&v),
            Reply::Outcome(o) => o,
            Reply::Unauthorized(status) => unauthorized(status),
        }
    }
}

pub struct OpenAiRedeemer {
    http: OutboundClient,
    config: ConfigStore,
    creds: Creds,
    cooldown: Cooldown,
}

impl OpenAiRedeemer {
    pub fn new(http: OutboundClient, config: ConfigStore, db: Database, vault: Arc<Vault>) -> Self {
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
        let cfg = self.config.current();
        let built = cfg
            .pollers
            .openai_base()
            .map_err(|e| e.to_string())
            .and_then(|base| {
                self.http
                    .post(Destination::Account, format!("{base}{OPENAI_REDEEM_PATH}"))
                    .map_err(|why| why.to_string())
            });
        let rb = match built {
            Ok(rb) => rb,
            Err(why) => return Reply::Outcome(not_sent(why)),
        };
        let redeem_id = openai_redeem_request_id(workspace, raw_grant, request_id);
        let mut rb = rb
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
    fn cooling_down(&self) -> Option<Duration> {
        self.cooldown.active()
    }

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
            Reply::Unauthorized(status) => {
                let fresh = self.creds.after_unauthorized(&account.id, &cred, status);
                match fresh.await {
                    Ok(fresh) => self.attempt(&fresh, &workspace, raw, request_id).await,
                    Err(o) => return o,
                }
            }
            r => r,
        };
        match reply {
            Reply::Json(v) => openai_reply(&v),
            Reply::Outcome(o) => o,
            Reply::Unauthorized(status) => unauthorized(status),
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
        for r in ["not_limited", "cooldown"] {
            assert!(matches!(
                map_anthropic_result(r),
                RedeemOutcome::Rejected { .. }
            ));
        }
        assert!(matches!(
            map_anthropic_result("ineligible"),
            RedeemOutcome::Refused { .. }
        ));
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

    fn wire_safe(id: &str) -> bool {
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    #[test]
    fn anthropic_request_id_is_wire_safe_and_fixed_length() {
        let long = "x:y.z@w/ ".repeat(40);
        assert!(long.len() > 300);
        let inputs: [(&str, &str, &str); 8] = [
            ("org-uuid-1", "ce_9", "rdm_a1:ce_9_1"),
            ("org.1", "ce.9", "rdm_a.b_1"),
            ("org@x", "g@1", "rdm_a@b_1"),
            ("org/1", "ce/9", "rdm_a/b_1"),
            ("org 1", "ce 9", "rdm a b 1"),
            ("örg-ü", "grant-é", "rdm_日本:語_1"),
            ("", "", ""),
            (&long, &long, &long),
        ];
        for (org, grant, req) in inputs {
            let id = anthropic_redeem_request_id(org, grant, req);
            assert_eq!(id.len(), 40, "{id}");
            assert!(id.starts_with("rdm_"), "{id}");
            assert!(wire_safe(&id), "{id}");
            assert!(!id.contains(':'), "{id}");
            let uuid = uuid::Uuid::parse_str(&id["rdm_".len()..]).unwrap();
            assert_eq!(uuid.get_version_num(), 5);
        }
    }

    #[test]
    fn anthropic_request_id_is_deterministic_and_distinct() {
        let a = anthropic_redeem_request_id("org", "ce_9", "rdm_a1:ce_9_1");
        assert_eq!(
            a,
            anthropic_redeem_request_id("org", "ce_9", "rdm_a1:ce_9_1")
        );
        // Any changed component changes the id.
        assert_ne!(
            a,
            anthropic_redeem_request_id("org2", "ce_9", "rdm_a1:ce_9_1")
        );
        assert_ne!(
            a,
            anthropic_redeem_request_id("org", "ce_8", "rdm_a1:ce_9_1")
        );
        assert_ne!(
            a,
            anthropic_redeem_request_id("org", "ce_9", "rdm_a1:ce_9_0")
        );
        // Retry suffix.
        assert_ne!(
            a,
            anthropic_redeem_request_id("org", "ce_9", "rdm_a1:ce_9_1_r1")
        );
        // Colon vs underscore.
        assert_ne!(
            anthropic_redeem_request_id("org", "g", "rdm_a:b_1"),
            anthropic_redeem_request_id("org", "g", "rdm_a_b_1")
        );
        // Delimiter shift between components.
        assert_ne!(
            anthropic_redeem_request_id("org", "a:b", "c"),
            anthropic_redeem_request_id("org", "a", "b:c")
        );
        assert_ne!(
            anthropic_redeem_request_id("o:a", "b", "c"),
            anthropic_redeem_request_id("o", "a:b", "c")
        );
        // The internal id (with its account prefix) never reaches the wire.
        let acct = anthropic_redeem_request_id("org", "ce_9", "rdm_acct-zz:ce_9_1");
        assert!(!acct.contains("acct-zz"), "{acct}");
        assert!(!acct.contains("ce_9"), "{acct}");
    }
}
