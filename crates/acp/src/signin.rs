//! Remote sign-in state machine for headless deployments.
//!
//! 1. `start_signin(provider, label)` returns either an OAuth authorize URL
//!    (PKCE S256 + `state`, for Claude Code, Codex and Antigravity) or a device
//!    code (Muse and Grok, via the official CLI's own login in the account's
//!    home: `muse login` starts the device flow itself, Grok's needs
//!    `--device-auth`).
//! 2. `complete_signin(flow_id, input)` accepts the pasted callback URL, the bare
//!    code, or `code#state`; validates `state` (only a bare code may lack it);
//!    exchanges the code; seals the resulting credential in the vault; adds the
//!    account to the live config
//!    (`http_oauth_enabled` as the caller chose at start, else the provider's
//!    [`SubscriptionProvider::new_account_http_oauth_default`]: on for Claude
//!    Code, off for the rest, so the compliance invariant holds);
//!    runs a first quota probe; and marks the account active. For Antigravity
//!    that probe also discovers and persists the account's Cloud Code project;
//!    an account left without one is reported `needs_signin` or `error` with a
//!    `probe_error`, never as healthy.
//!
//! [`SigninManager::start`] with an `account_id` re-signs an existing account:
//! the new credential replaces that account's vault entry in place and its
//! `needs_signin` flag and quota lock are cleared, instead of adding a new account.
//!
//! PKCE verifiers and device processes never leave this process and are
//! redacted from every `Debug` / `Serialize` output.

use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use pill_router_core::catalog::DiscoveredSourceKind;
use pill_router_core::config::{AccountConfig, SigninConfig, SigninProviderConfig};
use pill_router_core::netguard::{Destination, OutboundClient, error_text};
use pill_router_core::routing::{ModelPoolRouter, account_key};
use pill_router_core::{
    ConfigStore, CoreError, Database, OAuthCredential, SecretString, SubscriptionProvider, Vault,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::account_identity::{
    META_EMAIL, META_WORKSPACE_DOMAIN, META_WORKSPACE_TIER_PENDING, clean_domain, clean_email,
    clear_workspace_tier_pending, is_unpaid_plan, mark_workspace_tier_pending,
};
use crate::error::{AccountWork, AcpError, AcpResult};
use crate::grok;
use crate::harness::{DEFAULT_ACCESS_TOKEN_SECS, TERMINATE_GRACE, account_home, read_capped_line};
use crate::pollers::{
    META_ORG_REF, PollerRegistry, QuotaPoller, apply_poll_result_at, persist_plan_tiers,
    plan_tier_change, record_polled_models, record_unless_removed,
};
use crate::removal::{HomeWork, configured, create_new_home, in_use, unless_removed};
use crate::util::create_private_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenFormat {
    Json,
    Form,
}

/// OAuth endpoints for one provider. Every field is overridable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SigninEndpoints {
    pub authorize_url: String,
    pub token_url: String,
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<SecretString>,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub token_format: TokenFormat,
    #[serde(default)]
    pub extra_authorize_params: Vec<(String, String)>,
}

/// Sign-in configuration for all providers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SigninSettings {
    pub claude_code: SigninEndpoints,
    pub codex: SigninEndpoints,
    pub antigravity: SigninEndpoints,
    /// Arguments for the Muse CLI device login (`muse login` takes none and
    /// starts the device flow).
    pub muse_login_args: Vec<String>,
    /// Arguments for the Grok CLI device login.
    pub grok_login_args: Vec<String>,
    pub flow_ttl_secs: u64,
    /// Max seconds `complete_signin` waits for a device login to finish.
    pub device_wait_secs: u64,
}

impl Default for SigninSettings {
    fn default() -> Self {
        Self {
            // Public PKCE client of the Claude Code CLI (no client secret).
            claude_code: SigninEndpoints {
                authorize_url: "https://claude.com/cai/oauth/authorize".into(),
                token_url: "https://platform.claude.com/v1/oauth/token".into(),
                client_id: Some("9d1c250a-e61b-44d9-88ed-5944d1962f5e".into()),
                client_secret: None,
                redirect_uri: "https://platform.claude.com/oauth/code/callback".into(),
                scopes: vec![
                    "org:create_api_key".into(),
                    "user:profile".into(),
                    "user:inference".into(),
                    "user:sessions:claude_code".into(),
                    "user:mcp_servers".into(),
                    "user:file_upload".into(),
                    "user:plugins".into(),
                ],
                token_format: TokenFormat::Json,
                extra_authorize_params: vec![("code".into(), "true".into())],
            },
            // Public PKCE client of the open-source Codex CLI.
            codex: SigninEndpoints {
                authorize_url: "https://auth.openai.com/oauth/authorize".into(),
                token_url: "https://auth.openai.com/oauth/token".into(),
                client_id: Some("app_EMoamEEZ73f0CkXaXp7hrann".into()),
                client_secret: None,
                redirect_uri: "http://localhost:1455/auth/callback".into(),
                scopes: vec![
                    "openid".into(),
                    "profile".into(),
                    "email".into(),
                    "offline_access".into(),
                ],
                token_format: TokenFormat::Form,
                extra_authorize_params: vec![
                    ("id_token_add_organizations".into(), "true".into()),
                    ("codex_cli_simplified_flow".into(), "true".into()),
                ],
            },
            // Google OAuth clients need a secret, which is never shipped here:
            // configure `[signin.antigravity]` or the environment variables.
            antigravity: SigninEndpoints {
                authorize_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                token_url: "https://oauth2.googleapis.com/token".into(),
                client_id: None,
                client_secret: None,
                redirect_uri: "http://localhost:51121/oauth-callback".into(),
                scopes: vec![
                    "https://www.googleapis.com/auth/cloud-platform".into(),
                    "https://www.googleapis.com/auth/userinfo.email".into(),
                    "https://www.googleapis.com/auth/userinfo.profile".into(),
                    "https://www.googleapis.com/auth/cclog".into(),
                    "https://www.googleapis.com/auth/experimentsandconfigs".into(),
                    "https://www.googleapis.com/auth/aicode".into(),
                ],
                token_format: TokenFormat::Form,
                extra_authorize_params: vec![
                    ("access_type".into(), "offline".into()),
                    ("prompt".into(), "consent".into()),
                ],
            },
            muse_login_args: vec!["login".into()],
            grok_login_args: grok::LOGIN_ARGS.map(String::from).to_vec(),
            flow_ttl_secs: 15 * 60,
            device_wait_secs: 120,
        }
    }
}

/// The OAuth providers sign-in configures, with their environment prefix.
pub const OAUTH_PROVIDERS: [(SubscriptionProvider, &str); 3] = [
    (SubscriptionProvider::ClaudeCode, "CLAUDE_CODE"),
    (SubscriptionProvider::Codex, "CODEX"),
    (SubscriptionProvider::Antigravity, "ANTIGRAVITY"),
];

/// `PILL_ROUTER_<PROVIDER>_OAUTH_<FIELD>`.
pub fn oauth_env_var(provider: SubscriptionProvider, field: &str) -> String {
    format!(
        "PILL_ROUTER_{}_OAUTH_{field}",
        provider.as_str().to_ascii_uppercase()
    )
}

/// Why each token URL set in the environment would get no sign-in code or
/// refresh token, if so: the variable is named, its value never.
pub fn env_token_url_problems(get: impl Fn(&str) -> Option<String>) -> Vec<String> {
    OAUTH_PROVIDERS
        .iter()
        .filter_map(|(provider, _)| {
            let var = oauth_env_var(*provider, "TOKEN_URL");
            let url = get(&var).filter(|u| !u.trim().is_empty())?;
            pill_router_core::config::token_url_problem(&var, &url)
        })
        .collect()
}

impl SigninSettings {
    /// Defaults overlaid with `PILL_ROUTER_<PROVIDER>_OAUTH_<FIELD>` environment variables
    /// (`CLIENT_ID`, `CLIENT_SECRET`, `AUTHORIZE_URL`, `TOKEN_URL`, `REDIRECT_URI`, `SCOPES`).
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        Self::from_config_and_lookup(&SigninConfig::default(), get)
    }

    /// Effective settings: environment variables > `[signin.<provider>]` > defaults.
    pub fn from_config_and_env(cfg: &SigninConfig) -> Self {
        Self::from_config_and_lookup(cfg, |k| std::env::var(k).ok())
    }

    pub fn from_config_and_lookup(
        cfg: &SigninConfig,
        get: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let mut s = Self::default();
        for (provider, _) in OAUTH_PROVIDERS {
            let ep = s.endpoints_mut(provider);
            if let Some(c) = cfg.provider(provider) {
                apply_overrides(ep, c);
            }
            let var = |f: &str| get(&oauth_env_var(provider, f)).filter(|v| !v.trim().is_empty());
            let env = SigninProviderConfig {
                client_id: var("CLIENT_ID"),
                client_secret: var("CLIENT_SECRET").map(SecretString::new),
                authorize_url: var("AUTHORIZE_URL"),
                token_url: var("TOKEN_URL"),
                redirect_uri: var("REDIRECT_URI"),
                scopes: var("SCOPES").map(|v| v.split_whitespace().map(str::to_string).collect()),
            };
            apply_overrides(ep, &env);
        }
        s
    }

    fn endpoints_mut(&mut self, provider: SubscriptionProvider) -> &mut SigninEndpoints {
        match provider {
            SubscriptionProvider::ClaudeCode => &mut self.claude_code,
            SubscriptionProvider::Codex => &mut self.codex,
            SubscriptionProvider::Antigravity
            | SubscriptionProvider::Muse
            | SubscriptionProvider::Grok => &mut self.antigravity,
        }
    }

    pub fn endpoints(&self, provider: SubscriptionProvider) -> Option<&SigninEndpoints> {
        match provider {
            SubscriptionProvider::ClaudeCode => Some(&self.claude_code),
            SubscriptionProvider::Codex => Some(&self.codex),
            SubscriptionProvider::Antigravity => Some(&self.antigravity),
            SubscriptionProvider::Muse | SubscriptionProvider::Grok => None,
        }
    }
}

fn apply_overrides(ep: &mut SigninEndpoints, c: &SigninProviderConfig) {
    let set = |v: &Option<String>| v.clone().filter(|v| !v.trim().is_empty());
    if let Some(v) = set(&c.client_id) {
        ep.client_id = Some(v);
    }
    if let Some(v) = c.secret() {
        ep.client_secret = Some(v.clone());
    }
    if let Some(v) = set(&c.authorize_url) {
        ep.authorize_url = v;
    }
    if let Some(v) = set(&c.token_url) {
        ep.token_url = v;
    }
    if let Some(v) = set(&c.redirect_uri) {
        ep.redirect_uri = v;
    }
    if let Some(v) = c.scopes.as_ref().filter(|v| !v.is_empty()) {
        ep.scopes = v.clone();
    }
}

/// Where sign-in settings come from.
#[derive(Debug, Clone)]
pub enum SigninSettingsSource {
    /// Fixed settings (tests, embedders).
    Fixed(Box<SigninSettings>),
    /// Recomputed on every use from the live `[signin]` config and the
    /// environment, so config hot reloads apply without a restart.
    ConfigAndEnv,
    /// Recomputed on every use from the live `[signin]` config alone, ignoring
    /// the environment (tests and embedders that must not inherit it).
    ConfigOnly,
}

impl From<SigninSettings> for SigninSettingsSource {
    fn from(s: SigninSettings) -> Self {
        Self::Fixed(Box::new(s))
    }
}

impl SigninSettingsSource {
    pub fn resolve(&self, config: &ConfigStore) -> SigninSettings {
        match self {
            Self::Fixed(s) => (**s).clone(),
            Self::ConfigAndEnv => SigninSettings::from_config_and_env(&config.current().signin),
            Self::ConfigOnly => {
                SigninSettings::from_config_and_lookup(&config.current().signin, |_| None)
            }
        }
    }
}

/// Non-secret sign-in readiness of one provider (`GET /api/accounts/signin/providers`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SigninProviderStatus {
    pub provider: SubscriptionProvider,
    pub kind: SigninKind,
    pub ready: bool,
    /// Environment variables still to set before sign-in can work.
    pub missing: Vec<String>,
    /// Environment variables that configure this provider's sign-in.
    pub env_vars: Vec<String>,
    /// `config.toml` section that configures it, if any.
    pub config_section: Option<String>,
    pub hint: Option<String>,
}

impl SigninSettings {
    /// Readiness of every provider. `has_cli`: whether the CLI of a provider
    /// that signs in through its own
    /// ([`SubscriptionProvider::signs_in_with_cli`]) was found.
    pub fn readiness(
        &self,
        has_cli: impl Fn(SubscriptionProvider) -> bool,
    ) -> Vec<SigninProviderStatus> {
        let mut out = Vec::new();
        for (provider, _) in OAUTH_PROVIDERS {
            let ep = self.endpoints(provider).expect("oauth provider");
            let mut missing = Vec::new();
            if ep.client_id.is_none() {
                missing.push(oauth_env_var(provider, "CLIENT_ID"));
            }
            // Google rejects the token exchange without the client secret.
            let needs_secret = provider == SubscriptionProvider::Antigravity;
            if needs_secret && ep.client_secret.is_none() {
                missing.push(oauth_env_var(provider, "CLIENT_SECRET"));
            }
            let mut env_vars = vec![oauth_env_var(provider, "CLIENT_ID")];
            if needs_secret {
                env_vars.push(oauth_env_var(provider, "CLIENT_SECRET"));
            }
            let section = format!("signin.{}", provider.as_str());
            let hint = (!missing.is_empty()).then(|| {
                format!(
                    "Set {} (restart required) or add them to [{section}] in config.toml and reload.",
                    missing.join(" and ")
                )
            });
            out.push(SigninProviderStatus {
                provider,
                kind: SigninKind::OauthUrl,
                ready: missing.is_empty(),
                missing,
                env_vars,
                config_section: Some(section),
                hint,
            });
        }
        let with_cli = SubscriptionProvider::ALL
            .into_iter()
            .filter(SubscriptionProvider::signs_in_with_cli);
        out.extend(with_cli.map(|provider| SigninProviderStatus {
            provider,
            kind: SigninKind::DeviceCode,
            // Device sign-in needs no client config; a missing CLI only warns.
            ready: true,
            missing: Vec::new(),
            env_vars: Vec::new(),
            config_section: None,
            hint: (!has_cli(provider)).then(|| {
                format!(
                    "The {provider} CLI was not found on PATH; set [harness.binaries.{provider}] if it lives elsewhere."
                )
            }),
        }));
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SigninKind {
    OauthUrl,
    DeviceCode,
}

/// Returned by `start_signin`. Contains no secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SigninStart {
    pub flow_id: String,
    pub provider: SubscriptionProvider,
    pub kind: SigninKind,
    pub auth_url: String,
    pub user_code: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub instructions: String,
}

/// Returned by `complete_signin`. Contains no secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SigninResult {
    pub account_id: String,
    pub provider: SubscriptionProvider,
    pub status: String,
    pub plan_tier: Option<String>,
    /// A Google Workspace account whose plan still reads as free right after
    /// sign-in: Google has not reported its entitlement yet and the account
    /// is polled again shortly.
    #[serde(default)]
    pub plan_tier_pending: bool,
    /// The signed-in identity's email, when the provider shared it.
    #[serde(default)]
    pub email: Option<String>,
    pub probe_error: Option<String>,
}

/// Google's OpenID userinfo endpoint, asked for an Antigravity sign-in's
/// email and Workspace domain when the token response carries neither.
pub const GOOGLE_USERINFO_URL: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
/// Longest wait for the userinfo answer (it never blocks a sign-in for long).
pub const USERINFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Longest wait for the one re-probe inside a Workspace sign-in.
pub const WORKSPACE_REPROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

/// When a Google Workspace sign-in whose plan still reads as free is polled
/// again: once inside the sign-in after `inline`, then in the background at
/// each `background` offset from the end of the sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTierRetry {
    pub inline: std::time::Duration,
    pub background: Vec<std::time::Duration>,
}

impl Default for WorkspaceTierRetry {
    fn default() -> Self {
        Self {
            inline: std::time::Duration::from_secs(2),
            background: vec![
                std::time::Duration::from_secs(15),
                std::time::Duration::from_secs(45),
            ],
        }
    }
}

enum FlowKind {
    Pkce {
        verifier: SecretString,
        state: String,
        endpoints: SigninEndpoints,
    },
    Device {
        login: DeviceLogin,
        account_id: String,
        home: PathBuf,
    },
    /// A device login that the removal of its account ended. The flow stays,
    /// so that completing it is answered with the missing account.
    Ended,
}

/// A provider's own login command, running in the account's home. Dropping it
/// ends the command, then looks at what it left there (in this order).
struct DeviceLogin {
    child: crate::process::OwnedChild,
    /// A re-sign-in's; a new account's home is not there to be removed yet.
    work: Option<HomeWork>,
}

impl DeviceLogin {
    /// End the command, then see to the home: to the end, even if the caller
    /// goes away.
    async fn end(self) {
        let DeviceLogin { mut child, work } = self;
        let end = async move { child.shutdown(TERMINATE_GRACE).await };
        match work {
            Some(work) => drop(work.after(end).await),
            None => end.await,
        }
    }
}

/// Hand on each line `from` prints, and read it to its end even once nobody
/// listens, so the command never blocks on a full pipe. Never logged: the
/// lines hold a sign-in code.
async fn forward_lines(from: impl AsyncRead + Unpin, to: tokio::sync::mpsc::Sender<String>) {
    let mut reader = BufReader::new(from);
    let mut buf = Vec::new();
    while let Ok(Some(whole)) = read_capped_line(&mut reader, &mut buf, 16 * 1024).await {
        if whole {
            let _ = to.send(String::from_utf8_lossy(&buf).into_owned()).await;
        }
    }
}

/// See to the home a device login worked in, once its command is gone.
async fn finish(work: Option<HomeWork>) {
    if let Some(work) = work {
        work.finish().await;
    }
}

struct Flow {
    provider: SubscriptionProvider,
    label: String,
    /// Existing account this flow re-signs, if any.
    target_account_id: Option<String>,
    /// `http_oauth_enabled` of the account a new sign-in adds (unused when
    /// re-signing: the existing account keeps its own).
    http_oauth_enabled: bool,
    kind: FlowKind,
    expires_at: DateTime<Utc>,
}

impl fmt::Debug for Flow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match &self.kind {
            FlowKind::Pkce { .. } => "pkce",
            FlowKind::Device { .. } => "device",
            FlowKind::Ended => "ended",
        };
        f.debug_struct("Flow")
            .field("provider", &self.provider)
            .field("kind", &kind)
            .field("target_account_id", &self.target_account_id)
            .field("http_oauth_enabled", &self.http_oauth_enabled)
            .field("verifier", &pill_router_core::REDACTED)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_b64(n: usize) -> String {
    let mut buf = vec![0u8; n];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    b64url(&buf)
}

/// OAuth `state`: 32 random bytes, 43 URL-safe characters (shorter states are
/// rejected by some providers).
fn new_state() -> String {
    random_b64(32)
}

/// PKCE S256 challenge for a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

/// Whether pasted sign-in input is a callback URL or query string, which
/// always carry the `state` of their sign-in, and not only the code.
fn is_callback(input: &str) -> bool {
    let s = input.trim();
    s.starts_with("http://") || s.starts_with("https://") || s.contains("code=")
}

/// Split pasted sign-in input into `(code, state)`.
pub fn parse_callback_input(input: &str) -> AcpResult<(String, Option<String>)> {
    let s = input.trim();
    if s.is_empty() {
        return Err(AcpError::Signin("empty sign-in input".into()));
    }
    let from_pairs = |q: &str| {
        let mut code = None;
        let mut state = None;
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            match k.as_ref() {
                "code" => code = Some(v.to_string()),
                "state" => state = Some(v.to_string()),
                _ => {}
            }
        }
        (code, state)
    };
    if s.starts_with("http://") || s.starts_with("https://") {
        let u = url::Url::parse(s)
            .map_err(|e| AcpError::Signin(format!("invalid callback url: {e}")))?;
        let (mut code, mut state) = from_pairs(u.query().unwrap_or(""));
        if code.is_none() {
            (code, state) = from_pairs(u.fragment().unwrap_or(""));
        } else if state.is_none() {
            state = u
                .fragment()
                .map(str::to_string)
                .filter(|f| !f.contains('='));
        }
        if let Some(err) = url::form_urlencoded::parse(u.query().unwrap_or("").as_bytes())
            .find(|(k, _)| k == "error")
            .map(|(_, v)| v.to_string())
        {
            return Err(AcpError::Signin(format!("provider returned error: {err}")));
        }
        let code = code.ok_or_else(|| AcpError::Signin("callback url has no `code`".into()))?;
        return Ok((code, state));
    }
    if s.contains("code=") {
        let (code, state) = from_pairs(s.trim_start_matches('?'));
        let code = code.ok_or_else(|| AcpError::Signin("input has no `code`".into()))?;
        return Ok((code, state));
    }
    if let Some((code, state)) = s.split_once('#') {
        return Ok((
            code.to_string(),
            Some(state.to_string()).filter(|x| !x.is_empty()),
        ));
    }
    Ok((s.to_string(), None))
}

/// Decode a JWT payload without verification (the token came straight from the
/// provider's token endpoint over TLS; only non-secret claims are read).
fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// One non-blank string claim of an id token, read without verification
/// (see [`jwt_claims`]).
pub(crate) fn id_token_claim(token: &str, claim: &str) -> Option<String> {
    jwt_claims(token)?
        .get(claim)?
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// The Google Workspace domain (`hd`) a pasted callback URL (or bare query
/// string) carries, if any. Companion of [`parse_callback_input`], which it
/// leaves unchanged; any input that one rejects simply has no domain here.
pub fn callback_hosted_domain(input: &str) -> Option<String> {
    let s = input.trim();
    let parts: Vec<String> = if s.starts_with("http://") || s.starts_with("https://") {
        let u = url::Url::parse(s).ok()?;
        [u.query(), u.fragment()]
            .into_iter()
            .flatten()
            .map(str::to_string)
            .collect()
    } else if s.contains("hd=") {
        vec![s.trim_start_matches('?').to_string()]
    } else {
        return None;
    };
    parts.iter().find_map(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == "hd")
            .and_then(|(_, v)| clean_domain(&v))
    })
}

/// Whether the token grants reading the signed-in identity's email.
fn grants_email_scope(cred: &OAuthCredential) -> bool {
    cred.scopes.as_ref().is_some_and(|s| {
        s.iter()
            .any(|x| x == "email" || x.ends_with("/auth/userinfo.email"))
    })
}

/// `email`, else `sub`, from OIDC id-token claims.
fn oidc_account_ref(claims: Option<&Value>) -> Option<String> {
    let c = claims?;
    ["email", "sub"].iter().find_map(|k| {
        c.get(*k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

fn provider_prefix(p: SubscriptionProvider) -> &'static str {
    match p {
        SubscriptionProvider::ClaudeCode => "cc",
        SubscriptionProvider::Codex => "codex",
        SubscriptionProvider::Antigravity => "ag",
        SubscriptionProvider::Muse => "muse",
        SubscriptionProvider::Grok => "grok",
    }
}

fn slug(label: &str) -> String {
    let mut out = String::new();
    for c in label.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').chars().take(32).collect()
}

pub struct SigninManager {
    config: ConfigStore,
    db: Database,
    vault: Arc<Vault>,
    pool: Arc<ModelPoolRouter>,
    data_dir: PathBuf,
    http: OutboundClient,
    settings: SigninSettingsSource,
    pollers: PollerRegistry,
    flows: tokio::sync::Mutex<HashMap<String, Flow>>,
    userinfo_url: String,
    workspace_retry: WorkspaceTierRetry,
    /// Called once an account finished signing in (`active`), with its id
    /// and the time: the account health monitor starts a new epoch.
    on_signed_in: std::sync::OnceLock<SignedInHook>,
}

/// See [`SigninManager::set_on_signed_in`]. Runs inside
/// [`crate::credentials::credential_writes`], so it must not call that itself.
pub type SignedInHook = Arc<dyn Fn(&str, chrono::DateTime<chrono::Utc>) + Send + Sync>;

impl SigninManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: ConfigStore,
        db: Database,
        vault: Arc<Vault>,
        pool: Arc<ModelPoolRouter>,
        data_dir: impl Into<PathBuf>,
        http: OutboundClient,
        settings: impl Into<SigninSettingsSource>,
        pollers: PollerRegistry,
    ) -> Self {
        Self {
            config,
            db,
            vault,
            pool,
            data_dir: data_dir.into(),
            http,
            settings: settings.into(),
            pollers,
            flows: tokio::sync::Mutex::new(HashMap::new()),
            userinfo_url: GOOGLE_USERINFO_URL.into(),
            workspace_retry: WorkspaceTierRetry::default(),
            on_signed_in: std::sync::OnceLock::new(),
        }
    }

    /// Run `hook` each time an account finishes signing in (set once).
    pub fn set_on_signed_in(&self, hook: SignedInHook) {
        let _ = self.on_signed_in.set(hook);
    }

    /// Ask this userinfo endpoint instead of Google's (tests).
    pub fn with_userinfo_url(mut self, url: impl Into<String>) -> Self {
        self.userinfo_url = url.into();
        self
    }

    /// When a Workspace sign-in whose plan still reads as free is polled again.
    pub fn with_workspace_tier_retry(mut self, retry: WorkspaceTierRetry) -> Self {
        self.workspace_retry = retry;
        self
    }

    /// The effective settings right now (live config + environment unless fixed).
    pub fn settings(&self) -> SigninSettings {
        self.settings.resolve(&self.config)
    }

    /// Non-secret sign-in readiness of every provider.
    pub fn providers(&self) -> Vec<SigninProviderStatus> {
        let cfg = self.config.current();
        let path = std::env::var_os("PATH");
        self.settings().readiness(|p| {
            let bin = cfg.harness.binary_for(p).path;
            pill_router_core::config::find_on_path(&bin, path.as_deref()).is_some()
        })
    }

    /// Number of flows still waiting for completion.
    pub async fn pending(&self) -> usize {
        let now = Utc::now();
        let mut flows = self.flows.lock().await;
        flows.retain(|_, f| f.expires_at > now);
        let waiting = |f: &&Flow| !matches!(f.kind, FlowKind::Ended);
        flows.values().filter(waiting).count()
    }

    /// End the device logins that sign `account_id` in again, and wait for
    /// them. Call it once the account has left the config: a login that is
    /// not among the flows now ends itself when it would go there
    /// ([`Self::keep_flow`]).
    pub async fn end_logins_of(&self, account_id: &str) {
        let logins: Vec<DeviceLogin> = {
            let mut flows = self.flows.lock().await;
            flows
                .values_mut()
                .filter(|f| f.target_account_id.as_deref() == Some(account_id))
                .filter_map(|f| match std::mem::replace(&mut f.kind, FlowKind::Ended) {
                    FlowKind::Device { login, .. } => Some(login),
                    other => {
                        f.kind = other;
                        None
                    }
                })
                .collect()
        };
        futures::future::join_all(logins.into_iter().map(DeviceLogin::end)).await;
    }

    /// Put `flow` among those that wait to be completed, unless the account
    /// it signs in again has left the config. Looked at under the lock that
    /// [`Self::end_logins_of`] takes after that change: either it finds the
    /// flow's login, or the login ends here.
    async fn keep_flow(&self, flow_id: &str, flow: Flow) -> AcpResult<()> {
        let mut flows = self.flows.lock().await;
        let removed = match &flow.target_account_id {
            Some(id) if !configured(&self.config, id) => AcpError::removed(id, AccountWork::Signin),
            _ => {
                flows.insert(flow_id.to_string(), flow);
                return Ok(());
            }
        };
        drop(flows);
        if let FlowKind::Device { login, .. } = flow.kind {
            login.end().await;
        }
        Err(removed)
    }

    /// `e`, or that the account `target` was removed during the sign-in,
    /// which is then what matters, whatever else went wrong.
    fn or_removed(&self, target: Option<&str>, e: AcpError) -> AcpError {
        match target {
            Some(id) if !configured(&self.config, id) => {
                tracing::debug!(account = %id, error = %e, "account removed during its sign-in");
                AcpError::removed(id, AccountWork::Signin)
            }
            _ => e,
        }
    }

    fn new_account_id(&self, provider: SubscriptionProvider, label: &str) -> String {
        let cfg = self.config.current();
        let prefix = provider_prefix(provider);
        let base = match slug(label) {
            s if s.is_empty() => format!(
                "{prefix}-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ),
            s => format!("{prefix}-{s}"),
        };
        // A removed account's id is free once nothing works in its home any
        // more, which could still delete it.
        let taken = |id: &str| {
            cfg.account(id).is_some()
                || self.db.get_account(id).ok().flatten().is_some()
                || in_use(&self.data_dir, id)
        };
        if !taken(&base) {
            return base;
        }
        (2..)
            .map(|n| format!("{base}-{n}"))
            .find(|id| !taken(id))
            .expect("unbounded suffixes")
    }

    /// The configured account `id`, which must belong to `provider`.
    fn existing_account(
        &self,
        provider: SubscriptionProvider,
        id: &str,
    ) -> AcpResult<AccountConfig> {
        let account = self
            .config
            .current()
            .account(id)
            .cloned()
            .ok_or_else(|| CoreError::NotFound(format!("account `{id}`")))?;
        if account.provider != provider {
            return Err(CoreError::Invalid(format!(
                "account `{id}` belongs to {}, not {provider}",
                account.provider
            ))
            .into());
        }
        Ok(account)
    }

    /// Begin a sign-in flow for a new account.
    pub async fn start_signin(
        &self,
        provider: SubscriptionProvider,
        label: &str,
    ) -> AcpResult<SigninStart> {
        self.start(provider, label, None).await
    }

    /// Begin a sign-in flow. With `account_id`, the flow re-signs that existing
    /// account (same provider) in place instead of adding a new one.
    pub async fn start(
        &self,
        provider: SubscriptionProvider,
        label: &str,
        account_id: Option<&str>,
    ) -> AcpResult<SigninStart> {
        self.start_with(provider, label, account_id, None).await
    }

    /// [`Self::start`], choosing `http_oauth_enabled` for the account a new
    /// sign-in adds. `None` takes the provider's
    /// [`SubscriptionProvider::new_account_http_oauth_default`]. A re-sign
    /// never changes the existing account's setting, so it refuses `Some`;
    /// `Some(true)` for an ACP-only provider breaks the compliance invariant
    /// and is refused before any flow starts.
    pub async fn start_with(
        &self,
        provider: SubscriptionProvider,
        label: &str,
        account_id: Option<&str>,
        http_oauth_enabled: Option<bool>,
    ) -> AcpResult<SigninStart> {
        if account_id.is_some() && http_oauth_enabled.is_some() {
            return Err(CoreError::Invalid(
                "http_oauth_enabled applies only to a new account; \
                 a re-sign keeps the account's own setting"
                    .into(),
            )
            .into());
        }
        let http_oauth_enabled =
            http_oauth_enabled.unwrap_or(provider.new_account_http_oauth_default());
        provider.check_http_oauth(http_oauth_enabled)?;
        let target = account_id
            .map(|id| self.existing_account(provider, id))
            .transpose()?;
        let target_account_id = target.as_ref().map(|a| a.id.clone());
        let label = match &target {
            Some(a) if label.trim().is_empty() => a.label.as_str(),
            _ => label,
        };
        let settings = self.settings();
        let now = Utc::now();
        let expires_at = now + Duration::seconds(settings.flow_ttl_secs as i64);
        self.flows.lock().await.retain(|_, f| f.expires_at > now);
        let flow_id = format!("flow_{}", uuid::Uuid::new_v4().simple());

        if provider.signs_in_with_cli() {
            return self
                .start_device(
                    provider,
                    flow_id,
                    label,
                    target_account_id.clone(),
                    http_oauth_enabled,
                    expires_at,
                )
                .await
                .map_err(|e| self.or_removed(target_account_id.as_deref(), e));
        }
        let ep = settings
            .endpoints(provider)
            .cloned()
            .ok_or_else(|| AcpError::Config(format!("no OAuth endpoints for {provider}")))?;
        let client_id = ep.client_id.clone().ok_or_else(|| {
            AcpError::Config(format!(
                "{provider} sign-in needs an OAuth client id: set {} or [signin.{provider}] client_id",
                oauth_env_var(provider, "CLIENT_ID")
            ))
        })?;
        if provider == SubscriptionProvider::Antigravity && ep.client_secret.is_none() {
            return Err(AcpError::Config(format!(
                "{provider} sign-in needs an OAuth client secret: set {} or [signin.{provider}] client_secret",
                oauth_env_var(provider, "CLIENT_SECRET")
            )));
        }
        let verifier = SecretString::new(random_b64(32));
        let state = new_state();
        let mut url = url::Url::parse(&ep.authorize_url)
            .map_err(|e| AcpError::Config(format!("invalid authorize url: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            for (k, v) in &ep.extra_authorize_params {
                q.append_pair(k, v);
            }
            q.append_pair("response_type", "code")
                .append_pair("client_id", &client_id)
                .append_pair("redirect_uri", &ep.redirect_uri)
                .append_pair("scope", &ep.scopes.join(" "))
                .append_pair("code_challenge", &pkce_challenge(verifier.expose()))
                .append_pair("code_challenge_method", "S256")
                .append_pair("state", &state);
        }
        self.flows.lock().await.insert(
            flow_id.clone(),
            Flow {
                provider,
                label: label.to_string(),
                target_account_id,
                http_oauth_enabled,
                kind: FlowKind::Pkce {
                    verifier,
                    state,
                    endpoints: ep,
                },
                expires_at,
            },
        );
        Ok(SigninStart {
            flow_id,
            provider,
            kind: SigninKind::OauthUrl,
            auth_url: url.to_string(),
            user_code: None,
            expires_at,
            instructions: "Open the link, approve access, then paste the final callback URL (or the code shown) to finish."
                .into(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_device(
        &self,
        provider: SubscriptionProvider,
        flow_id: String,
        label: &str,
        target_account_id: Option<String>,
        http_oauth_enabled: bool,
        expires_at: DateTime<Utc>,
    ) -> AcpResult<SigninStart> {
        // A re-sign-in logs in again inside the account's existing home.
        let account_id = target_account_id
            .clone()
            .unwrap_or_else(|| self.new_account_id(provider, label));
        let home = account_home(&self.data_dir, provider, &account_id);
        let (work, made) = match &target_account_id {
            Some(id) => unless_removed(&self.config, id, |_| {
                let work = HomeWork::new(&self.config, &self.db, &self.data_dir, id);
                (Some(work), create_private_dir(&home))
            })
            .ok_or_else(|| AcpError::removed(id, AccountWork::Signin))?,
            None => {
                let (home, id) = (home.clone(), account_id.clone());
                // The sweep may be deleting a leftover in this turn.
                let made = tokio::task::spawn_blocking(move || create_new_home(&home, &id)).await;
                (None, made.unwrap_or_else(|e| Err(e.into())))
            }
        };
        made?;
        let (child, auth_url, user_code) = match self.launch_login(provider, &home).await {
            Ok(launched) => launched,
            Err(e) => {
                finish(work).await;
                return Err(e);
            }
        };
        self.keep_flow(
            &flow_id,
            Flow {
                provider,
                label: label.to_string(),
                target_account_id,
                http_oauth_enabled,
                kind: FlowKind::Device {
                    login: DeviceLogin { child, work },
                    account_id,
                    home,
                },
                expires_at,
            },
        )
        .await?;
        Ok(SigninStart {
            flow_id,
            provider,
            kind: SigninKind::DeviceCode,
            auth_url,
            user_code,
            expires_at,
            instructions:
                "Open the link, enter the code, approve, then call complete with this flow id."
                    .into(),
        })
    }

    /// Run the provider's own login in `home` until it prints its link: the
    /// command, the link and the code to enter there.
    async fn launch_login(
        &self,
        provider: SubscriptionProvider,
        home: &std::path::Path,
    ) -> AcpResult<(crate::process::OwnedChild, String, Option<String>)> {
        if provider == SubscriptionProvider::Grok {
            return self.launch_grok_login(home).await;
        }
        let bin = self.config.current().harness.binary_for(provider);
        let mut child = crate::process::OwnedChild::new(
            crate::harness::provider_command(provider, &bin.path, home)?
                .args(&self.settings().muse_login_args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| AcpError::Signin(format!("cannot start `{}` login: {e}", bin.path)))?,
        );
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Signin("no stdout".into()))?;
        let mut lines = BufReader::new(stdout).lines();
        let mut auth_url = None;
        let mut user_code = None;
        let scan = async {
            while let Ok(Some(line)) = lines.next_line().await {
                for tok in line.split_whitespace() {
                    let t = tok.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '"' | '\''));
                    if auth_url.is_none() && (t.starts_with("https://") || t.starts_with("http://"))
                    {
                        auth_url = Some(t.to_string());
                    }
                }
                let lower = line.to_ascii_lowercase();
                if user_code.is_none()
                    && let Some(i) = lower.find("code")
                {
                    let rest = &line[i + 4..];
                    let rest = rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
                    if let Some(code) = rest.split_whitespace().next() {
                        let code =
                            code.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                        if !code.is_empty() && !code.starts_with("http") {
                            user_code = Some(code.to_string());
                        }
                    }
                }
                if auth_url.is_some() && user_code.is_some() {
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(30), scan).await;
        // Keep draining so the CLI never blocks on a full pipe.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        let auth_url = auth_url
            .ok_or_else(|| AcpError::Signin("device login printed no verification url".into()))?;
        Ok((child, auth_url, user_code))
    }

    /// [`Self::launch_login`] for Grok, whose CLI prints the link and the code
    /// for a person at a terminal: today on stderr, so both outputs are read.
    async fn launch_grok_login(
        &self,
        home: &std::path::Path,
    ) -> AcpResult<(crate::process::OwnedChild, String, Option<String>)> {
        let provider = SubscriptionProvider::Grok;
        grok::write_settings(home)?;
        let bin = self.config.current().harness.binary_for(provider);
        let mut child = crate::process::OwnedChild::new(
            crate::harness::provider_command(provider, &bin.path, home)?
                .args(&self.settings().grok_login_args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| AcpError::Signin(format!("cannot start `{}` login: {e}", bin.path)))?,
        );
        let (lines, mut printed) = tokio::sync::mpsc::channel(16);
        if let Some(out) = child.stdout.take() {
            tokio::spawn(forward_lines(out, lines.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(forward_lines(err, lines.clone()));
        }
        drop(lines);
        let mut found = grok::LoginOutput::default();
        let scan = async {
            while let Some(line) = printed.recv().await {
                if found.read(&line) {
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(30), scan).await;
        let url = found
            .url
            .ok_or_else(|| AcpError::Signin("device login printed no verification url".into()))?;
        Ok((child, url, found.code))
    }

    /// Finish a flow with the pasted callback URL / code (ignored for device flows).
    ///
    /// Signing in again an account that is gone is "not found"; one removed
    /// before this ends is [`AcpError::AccountRemoved`].
    pub async fn complete_signin(&self, flow_id: &str, input: &str) -> AcpResult<SigninResult> {
        let flow = self.flows.lock().await.remove(flow_id).ok_or_else(|| {
            AcpError::Signin(format!("unknown or finished sign-in flow `{flow_id}`"))
        })?;
        if flow.expires_at <= Utc::now() {
            return Err(AcpError::Signin("sign-in flow expired; start again".into()));
        }
        let target = flow.target_account_id.clone();
        if let Some(id) = &target {
            self.existing_account(flow.provider, id)?;
        }
        self.complete_flow(flow_id, flow, input)
            .await
            .map_err(|e| self.or_removed(target.as_deref(), e))
    }

    async fn complete_flow(
        &self,
        flow_id: &str,
        flow: Flow,
        input: &str,
    ) -> AcpResult<SigninResult> {
        match flow.kind {
            FlowKind::Pkce {
                ref verifier,
                ref state,
                ref endpoints,
            } => {
                let (code, got_state) = match parse_callback_input(input) {
                    Ok(v) => v,
                    Err(e) => {
                        self.keep_flow(flow_id, flow).await?;
                        return Err(e);
                    }
                };
                let refused = match got_state.as_deref() {
                    Some(s) if s == state => None,
                    Some(_) => Some("state mismatch: this code belongs to a different sign-in"),
                    // Some providers show only a code.
                    None if !is_callback(input) => None,
                    None => Some(
                        "this address has no `state`: paste the whole address, or only the code",
                    ),
                };
                if let Some(why) = refused {
                    self.keep_flow(flow_id, flow).await?;
                    return Err(AcpError::Signin(why.into()));
                }
                let mut cred = self
                    .exchange(flow.provider, endpoints, &code, state, verifier)
                    .await?;
                let hosted_domain = self.identify(flow.provider, &mut cred, input).await;
                let hosted_domain = hosted_domain.as_deref();
                match &flow.target_account_id {
                    Some(id) => {
                        let target = self.existing_account(flow.provider, id)?;
                        self.record_account(
                            flow.provider,
                            id,
                            &flow.label,
                            Some(&cred),
                            Some(target),
                            flow.http_oauth_enabled,
                            hosted_domain,
                        )
                        .await
                    }
                    None => {
                        let account_id = self.new_account_id(flow.provider, &flow.label);
                        self.record_account(
                            flow.provider,
                            &account_id,
                            &flow.label,
                            Some(&cred),
                            None,
                            flow.http_oauth_enabled,
                            hosted_domain,
                        )
                        .await
                    }
                }
            }
            FlowKind::Device {
                mut login,
                account_id,
                home,
            } => {
                let wait = std::time::Duration::from_secs(self.settings().device_wait_secs);
                let Ok(status) = tokio::time::timeout(wait, login.child.wait()).await else {
                    self.keep_flow(
                        flow_id,
                        Flow {
                            kind: FlowKind::Device {
                                login,
                                account_id,
                                home,
                            },
                            ..flow
                        },
                    )
                    .await?;
                    return Err(AcpError::Signin(
                        "device login is still waiting for approval; try again shortly".into(),
                    ));
                };
                // The login exited: end what is left of its process group now,
                // while its group id is still its own.
                let DeviceLogin { child, work } = login;
                drop(child);
                let recorded = async {
                    let status = status?;
                    if !status.success() {
                        return Err(AcpError::Signin(format!("device login failed ({status})")));
                    }
                    let provider = flow.provider;
                    let cred =
                        crate::harness::read_home_credential(provider, &home).map(|(cred, _)| cred);
                    if cred.is_none() && provider == SubscriptionProvider::Grok {
                        return Err(AcpError::Signin(
                            "the Grok CLI ended without a sign-in; start again".into(),
                        ));
                    }
                    let target = flow
                        .target_account_id
                        .as_deref()
                        .map(|id| self.existing_account(provider, id))
                        .transpose()?;
                    self.record_account(
                        provider,
                        &account_id,
                        &flow.label,
                        cred.as_ref(),
                        target,
                        flow.http_oauth_enabled,
                        None,
                    )
                    .await
                }
                .await;
                finish(work).await;
                recorded
            }
            // Only for an account added again under the removed one's id.
            FlowKind::Ended => Err(AcpError::removed(
                flow.target_account_id.as_deref().unwrap_or_default(),
                AccountWork::Signin,
            )),
        }
    }

    async fn exchange(
        &self,
        provider: SubscriptionProvider,
        ep: &SigninEndpoints,
        code: &str,
        state: &str,
        verifier: &SecretString,
    ) -> AcpResult<OAuthCredential> {
        let client_id = ep.client_id.clone().unwrap_or_default();
        let mut fields: Vec<(&str, String)> = vec![
            ("grant_type", "authorization_code".into()),
            ("code", code.to_string()),
            ("redirect_uri", ep.redirect_uri.clone()),
            ("client_id", client_id),
            ("code_verifier", verifier.expose().to_string()),
        ];
        if let Some(secret) = &ep.client_secret {
            fields.push(("client_secret", secret.expose().to_string()));
        }
        let rb = self
            .http
            .post(Destination::Account, &ep.token_url)
            .map_err(|why| AcpError::Signin(format!("token exchange refused: {why}")))?
            .header("accept", "application/json");
        let rb = match ep.token_format {
            TokenFormat::Json => {
                fields.push(("state", state.to_string()));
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
            .map_err(|e| AcpError::Signin(format!("token exchange failed: {}", error_text(e))))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(AcpError::Signin(format!(
                "token exchange rejected (HTTP {}): {}",
                status.as_u16(),
                crate::pollers::error_summary(&text)
            )));
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|_| AcpError::Signin("token endpoint returned invalid JSON".into()))?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let access = s("access_token")
            .ok_or_else(|| AcpError::Signin("token response has no access_token".into()))?;
        let id_token = s("id_token");
        let claims = id_token.as_deref().and_then(jwt_claims);
        let auth_claims = claims
            .as_ref()
            .and_then(|c| c.get("https://api.openai.com/auth"));
        let account_ref = auth_claims
            .and_then(|a| a.get("chatgpt_account_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| s("account_id"))
            .or_else(|| {
                v.pointer("/account/uuid")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            // Standard OIDC claims (Google issues no provider account id).
            .or_else(|| oidc_account_ref(claims.as_ref()));
        let plan_tier = auth_claims
            .and_then(|a| a.get("chatgpt_plan_type"))
            .and_then(Value::as_str)
            .map(str::to_string);
        // The OIDC `email` claim, else the email Anthropic's token response
        // names for the account.
        let email = claims
            .as_ref()
            .and_then(|c| c.get("email"))
            .and_then(Value::as_str)
            .and_then(clean_email)
            .or_else(|| {
                ["/account/email_address", "/account/email"]
                    .iter()
                    .find_map(|p| v.pointer(p).and_then(Value::as_str).and_then(clean_email))
            });
        let now = Utc::now();
        // Out of range counts as missing: a 401 then renews the token.
        // Antigravity's is renewed by its expiry alone before a harness
        // starts, so without a usable one it gets the usual lifetime.
        let expires_at = crate::util::num(v.get("expires_in"))
            .and_then(|secs| crate::util::secs_from(now, secs))
            .or_else(|| {
                (provider == SubscriptionProvider::Antigravity)
                    .then(|| now + Duration::seconds(DEFAULT_ACCESS_TOKEN_SECS))
            });
        Ok(OAuthCredential {
            access_token: SecretString::new(access),
            refresh_token: s("refresh_token").map(SecretString::new),
            id_token: id_token.map(SecretString::new),
            expires_at,
            account_ref,
            plan_tier,
            scopes: OAuthCredential::parse_scope(v.get("scope").and_then(Value::as_str)),
            email,
            login_ends_at: crate::util::login_end_in(v.get("refresh_token_expires_in"), now),
        })
    }

    /// The Google Workspace domain of an Antigravity sign-in (the id token's
    /// `hd` claim, else the callback's `hd=`), filling the credential's email
    /// on the way. When either is still unknown and the token may read the
    /// email, Google's userinfo is asked once, briefly; a failure there never
    /// fails the sign-in. Nothing here is logged.
    async fn identify(
        &self,
        provider: SubscriptionProvider,
        cred: &mut OAuthCredential,
        input: &str,
    ) -> Option<String> {
        if provider != SubscriptionProvider::Antigravity {
            return None;
        }
        let mut hd = cred
            .id_token
            .as_ref()
            .and_then(|t| id_token_claim(t.expose(), "hd"))
            .and_then(|d| clean_domain(&d))
            .or_else(|| callback_hosted_domain(input));
        // Google's id token always names a Workspace account's `hd`: with an
        // id token and its email, a missing `hd` means a personal account.
        let ask = (cred.email.is_none() || (cred.id_token.is_none() && hd.is_none()))
            && grants_email_scope(cred);
        let info = if ask {
            self.userinfo(cred.access_token.expose()).await
        } else {
            None
        };
        if let Some((email, domain)) = info {
            if cred.email.is_none() {
                cred.email = email;
            }
            if hd.is_none() {
                hd = domain;
            }
        }
        hd
    }

    /// `(email, hd)` from the userinfo endpoint, or `None` when it cannot be
    /// read in [`USERINFO_TIMEOUT`].
    async fn userinfo(&self, token: &str) -> Option<(Option<String>, Option<String>)> {
        let resp = self
            .http
            .get(Destination::Account, &self.userinfo_url)
            .ok()?
            .bearer_auth(token)
            .header("accept", "application/json")
            .timeout(USERINFO_TIMEOUT)
            .send()
            .await
            .ok();
        let Some(resp) = resp else {
            tracing::debug!("userinfo unavailable at sign-in");
            return None;
        };
        if !resp.status().is_success() {
            tracing::debug!(
                status = resp.status().as_u16(),
                "userinfo refused at sign-in"
            );
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        Some((
            v.get("email").and_then(Value::as_str).and_then(clean_email),
            v.get("hd").and_then(Value::as_str).and_then(clean_domain),
        ))
    }

    /// Store the sign-in's email and Workspace domain in the account meta.
    /// A re-sign-in without an email keeps the stored one only when it is
    /// provably the same identity (`same_identity`); a sign-in without a
    /// Workspace domain clears the stored one. Any pending plan starts over.
    fn record_identity(
        &self,
        account_id: &str,
        email: Option<&str>,
        hosted_domain: Option<&str>,
        same_identity: bool,
    ) -> AcpResult<()> {
        match email.and_then(clean_email) {
            Some(e) => self.db.set_account_meta(account_id, META_EMAIL, &e)?,
            None if same_identity => {}
            None => self.db.delete_account_meta(account_id, META_EMAIL)?,
        }
        match hosted_domain.and_then(clean_domain) {
            Some(d) => self
                .db
                .set_account_meta(account_id, META_WORKSPACE_DOMAIN, &d)?,
            None => self
                .db
                .delete_account_meta(account_id, META_WORKSPACE_DOMAIN)?,
        }
        self.db
            .delete_account_meta(account_id, META_WORKSPACE_TIER_PENDING)?;
        Ok(())
    }

    /// Whether `cred` provably signs in the identity whose credential the
    /// vault holds for `account_id` (both name the same `account_ref`).
    fn same_identity(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        cred: &OAuthCredential,
    ) -> bool {
        match crate::credentials::load_vault_credential(&self.db, &self.vault, provider, account_id)
        {
            Ok(Some(old)) => matches!(
                (old.account_ref.as_deref(), cred.account_ref.as_deref()),
                (Some(a), Some(b)) if a == b
            ),
            _ => false,
        }
    }

    /// Poll a just-signed-in Workspace account again in the background, at
    /// each offset of `at`, until its plan reads as paid. Each try reloads
    /// the live account and its stored credential and stops early once the
    /// account is removed, disabled, needs sign-in or already has a paid
    /// plan. The pending mark is cleared when it ends.
    fn spawn_workspace_tier_follow_up(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        at: Vec<std::time::Duration>,
    ) {
        let Some(poller) = self.pollers.get(&provider).cloned() else {
            clear_workspace_tier_pending(&self.db, account_id);
            return;
        };
        let (config, db, vault, pool) = (
            self.config.clone(),
            self.db.clone(),
            self.vault.clone(),
            self.pool.clone(),
        );
        let id = account_id.to_string();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now();
            for offset in at {
                tokio::time::sleep_until(start + offset).await;
                let again = workspace_tier_retry(
                    &config,
                    &db,
                    &vault,
                    &pool,
                    poller.as_ref(),
                    provider,
                    &id,
                )
                .await;
                if !again {
                    break;
                }
            }
            clear_workspace_tier_pending(&db, &id);
        });
    }

    /// A re-sign-in of an Antigravity account as a *different* Google identity
    /// (its `account_ref` changed): the stored Cloud Code project belongs to
    /// the old identity, so it is dropped before the new credential is
    /// written (which would restore it) and the first probe finds the new
    /// identity's own. Its stored plan details go with it.
    ///
    /// An old vault entry that can't be read (it fails to decrypt or parse)
    /// never aborts the re-sign-in, which is how such an account recovers:
    /// its identity is unknown, so the project is dropped too.
    fn forget_project_of_another_identity(
        &self,
        account: &AccountConfig,
        cred: &OAuthCredential,
    ) -> AcpResult<()> {
        if account.provider != SubscriptionProvider::Antigravity {
            return Ok(());
        }
        let forget = match crate::credentials::load_vault_credential(
            &self.db,
            &self.vault,
            account.provider,
            &account.id,
        ) {
            Ok(old) => {
                let changed = match (
                    old.and_then(|c| c.account_ref).as_deref(),
                    cred.account_ref.as_deref(),
                ) {
                    (Some(a), Some(b)) => a != b,
                    _ => false,
                };
                if changed {
                    tracing::info!(account = %account.id, "re-signed in as another Google identity; its Cloud Code project is looked up again");
                }
                changed
            }
            Err(e) => {
                tracing::warn!(account = %account.id, error = %e, "the replaced credential could not be read; its Cloud Code project is looked up again");
                true
            }
        };
        if forget {
            self.db
                .delete_account_meta(&account.id, crate::antigravity_project::META_PROJECT_ID)?;
            // The old identity's plan details (credits, quota note) are not
            // the new one's: the next poll records its own.
            self.db
                .delete_account_meta(&account.id, crate::pollers::META_PLAN_DETAILS)?;
        }
        Ok(())
    }

    /// A re-sign-in that cannot prove it is the same identity (its
    /// `account_ref` changed, either side has none, or the old vault entry
    /// is missing or unreadable) may now sit in another provider
    /// organization: the stored organization is dropped from storage and the
    /// router's organization board, so org-aware failover never steers by a
    /// stale one. The next successful poll records the right one.
    fn forget_org_unless_same_identity(
        &self,
        account: &AccountConfig,
        cred: &OAuthCredential,
    ) -> AcpResult<()> {
        let same = match crate::credentials::load_vault_credential(
            &self.db,
            &self.vault,
            account.provider,
            &account.id,
        ) {
            Ok(old) => matches!(
                (
                    old.and_then(|c| c.account_ref).as_deref(),
                    cred.account_ref.as_deref(),
                ),
                (Some(a), Some(b)) if a == b
            ),
            Err(_) => false,
        };
        if !same {
            self.db.delete_account_meta(&account.id, META_ORG_REF)?;
            self.pool.orgs().remove(&account.id);
        }
        Ok(())
    }

    /// A re-signed account's harness home may hold the old credential; replace it
    /// so home/vault reconciliation can never resurrect the stale copy.
    fn write_home_credential(
        &self,
        account: &AccountConfig,
        cred: &OAuthCredential,
    ) -> AcpResult<()> {
        let home = account_home(&self.data_dir, account.provider, &account.id);
        if !home.exists() {
            return Ok(());
        }
        let settings = self.settings();
        // Also keeps an Antigravity account's stored Cloud Code project in
        // the rewritten token file (a new grant starts the file over).
        crate::credentials::write_home(
            &self.db,
            account.provider,
            &account.id,
            &home,
            cred,
            settings.endpoints(account.provider),
        )?;
        Ok(())
    }

    /// Store a new account's sign-in, as one step for whoever else writes the
    /// account's credential.
    fn store_signed_in(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        label: &str,
        cred: Option<&OAuthCredential>,
        hosted_domain: Option<&str>,
    ) -> AcpResult<()> {
        crate::credentials::credential_writes(account_id, || {
            self.db
                .upsert_account(account_id, provider, label, "pending")?;
            if let Some(c) = cred {
                self.store_identity(provider, account_id, c, hosted_domain, false)?;
            }
            Ok(())
        })
    }

    /// Store a re-sign-in's row, home copy, vault copy and identity, and lift
    /// what the old credential was held back by, as one step for whoever else
    /// writes the account's credential (a token refresh that ends now keeps
    /// what this stored). Nothing at all once the account has left the config.
    pub(crate) fn store_signed_in_again(
        &self,
        account: &AccountConfig,
        cred: Option<&OAuthCredential>,
        hosted_domain: Option<&str>,
    ) -> AcpResult<()> {
        let (id, provider) = (account.id.as_str(), account.provider);
        self.record_signed_in(account, |live| {
            // A CLI's own login wrote its home already.
            if let Some(c) = cred
                && !provider.signs_in_with_cli()
            {
                // Before the home copy, which would take the project along.
                self.forget_project_of_another_identity(live, c)?;
                self.forget_org_unless_same_identity(live, c)?;
                self.write_home_credential(live, c)?;
            }
            self.db
                .upsert_account(id, provider, &live.label, "pending")?;
            if let Some(c) = cred {
                // Read before the new credential replaces the old one.
                let same_identity = self.same_identity(provider, id, c);
                self.store_identity(provider, id, c, hosted_domain, same_identity)?;
            }
            // The fresh credential lifts the sign-in block and any quota lock.
            self.pool.quotas().set_flags(id, Some(false), None);
            self.pool.locks().clear(&account_key(id));
            // A new plan may include models the old one refused, and a
            // wildcard name cached as unknown while it refused them is
            // asked again.
            self.pool.clear_account_model_locks(id);
            Ok(())
        })?
    }

    /// The credential, when its login ends (Claude Code), whose it is, and the
    /// end of a verification latch.
    /// Inside [`credential_writes`](crate::credentials::credential_writes).
    fn store_identity(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        cred: &OAuthCredential,
        hosted_domain: Option<&str>,
        same_identity: bool,
    ) -> AcpResult<()> {
        crate::credentials::store_vault_credential(&self.db, &self.vault, account_id, cred)?;
        crate::credentials::record_login(
            &self.db,
            provider,
            account_id,
            self.pool.now(),
            cred.login_ends_at,
        );
        self.record_identity(
            account_id,
            cred.email.as_deref(),
            hosted_domain,
            same_identity,
        )?;
        // A fresh sign-in is how a verified account comes back: the probe
        // after it says whether it still needs verification.
        crate::validation::clear_validation_latch(Some(&self.pool), &self.db, account_id)?;
        Ok(())
    }

    /// [`record_unless_removed`] for a sign-in, which ends with an error when
    /// the account was removed under it.
    fn record_signed_in<T>(
        &self,
        account: &AccountConfig,
        record: impl FnOnce(&AccountConfig) -> T,
    ) -> AcpResult<T> {
        record_unless_removed(&self.config, account, record)
            .ok_or_else(|| AcpError::removed(&account.id, AccountWork::Signin))
    }

    /// Store the sign-in and probe the account. `existing` is the configured
    /// account a re-sign-in updates in place (its `http_oauth_enabled` kept as
    /// is); otherwise a new account is added with `http_oauth_enabled`.
    #[allow(clippy::too_many_arguments)]
    async fn record_account(
        &self,
        provider: SubscriptionProvider,
        account_id: &str,
        label: &str,
        cred: Option<&OAuthCredential>,
        existing: Option<AccountConfig>,
        http_oauth_enabled: bool,
        hosted_domain: Option<&str>,
    ) -> AcpResult<SigninResult> {
        let account = match existing {
            Some(account) => {
                self.store_signed_in_again(&account, cred, hosted_domain)?;
                account
            }
            None => {
                let label = if label.trim().is_empty() {
                    account_id
                } else {
                    label
                };
                self.store_signed_in(provider, account_id, label, cred, hosted_domain)?;
                let plan_tier = cred.and_then(|c| c.plan_tier.clone()).unwrap_or_default();
                let account = AccountConfig {
                    id: account_id.to_string(),
                    provider,
                    label: label.to_string(),
                    enabled: true,
                    // Chosen (and checked against the compliance invariant) at start.
                    http_oauth_enabled,
                    plan_tier,
                    priority: 0,
                    weight: 1,
                };
                let acct = account.clone();
                self.config.update(move |c| {
                    if c.account(&acct.id).is_none() {
                        c.accounts.push(acct);
                    }
                    Ok(())
                })?;
                account
            }
        };

        // A failed first probe must not leave the account looking healthy.
        let mut status = if cred.is_some() || provider == SubscriptionProvider::Muse {
            "active".to_string()
        } else {
            "needs_signin".to_string()
        };
        let mut probe_error = None;
        let mut plan = cred.and_then(|c| c.plan_tier.clone());
        if let Some(poller) = self.pollers.get(&provider) {
            let poll_started_at = self.pool.now();
            match poller.poll(&account, cred).await {
                Ok(r) => {
                    // A blank probed plan never overrides the token's.
                    plan = r
                        .plan_tier
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .or(plan);
                    // Written with the label the account has now (a rename
                    // during the probe wins over the snapshot).
                    status = self.record_signed_in(&account, |live| {
                        // A new Grok account's models are listed from here
                        // on, not from the next poll.
                        let listed = || {
                            let rows = self.pool.catalog().discovered();
                            // An API provider may have the same id.
                            rows.iter().any(|m| {
                                m.source_kind == DiscoveredSourceKind::Subscription
                                    && m.source_id == live.id
                            })
                        };
                        if provider == SubscriptionProvider::Grok && !listed() {
                            record_polled_models(
                                &self.config,
                                &self.pool,
                                &self.db,
                                live,
                                &r,
                                poll_started_at,
                            );
                        }
                        apply_poll_result_at(&self.pool, &self.db, live, &r, Some(poll_started_at))
                    })??;
                    // E.g. an Antigravity account without a Cloud Code project.
                    probe_error = r.problem.clone();
                }
                Err(e) => {
                    status = "error".to_string();
                    probe_error = Some(e.to_string());
                }
            }
        }
        // A Google Workspace account can read as free for a moment after a
        // new entitlement: ask once more right away, then (still free) mark
        // its plan pending and keep asking in the background.
        let mut plan_tier_pending = false;
        let workspace = provider == SubscriptionProvider::Antigravity
            && cred.is_some()
            && hosted_domain.and_then(clean_domain).is_some();
        let reprobe = if workspace && status == "active" && is_unpaid_plan(plan.as_deref()) {
            self.pollers.get(&provider)
        } else {
            None
        };
        if let Some(poller) = reprobe {
            let inline = self.workspace_retry.inline;
            if !inline.is_zero() {
                tokio::time::sleep(inline).await;
            }
            let poll_started_at = self.pool.now();
            // Bounded: a slow answer is read as still free, and the
            // background follow-up carries on.
            let reprobe =
                tokio::time::timeout(WORKSPACE_REPROBE_TIMEOUT, poller.poll(&account, cred)).await;
            match reprobe {
                // Only a clean answer replaces the first probe's.
                Ok(Ok(r)) if !r.needs_signin && !r.validation_required && r.problem.is_none() => {
                    plan = r
                        .plan_tier
                        .as_deref()
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .or(plan);
                    status = self.record_signed_in(&account, |live| {
                        apply_poll_result_at(&self.pool, &self.db, live, &r, Some(poll_started_at))
                    })??;
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::debug!(account = %account_id, error = %e, "workspace plan re-probe failed");
                }
                Err(_) => {
                    tracing::debug!(account = %account_id, "workspace plan re-probe timed out");
                }
            }
            plan_tier_pending = status == "active" && is_unpaid_plan(plan.as_deref());
        }
        // A probe that failed recorded nothing above: this is where a removal
        // during it is seen.
        self.record_signed_in(&account, |_| {
            if plan_tier_pending {
                mark_workspace_tier_pending(&self.db, account_id, self.pool.now())?;
            }
            if probe_error.is_some() || !self.pollers.contains_key(&provider) {
                pill_router_core::events::set_account_status_noting_signin(
                    &self.db,
                    account_id,
                    &status,
                    probe_error.as_deref(),
                    self.pool.now(),
                )?;
            }
            AcpResult::Ok(())
        })??;
        // The account was created (or kept) before the probe read the plan:
        // record it now so the account list shows it straight away.
        if let Some(p) = plan_tier_change(&account, plan.as_deref()) {
            persist_plan_tiers(&self.config, vec![(account_id.to_string(), p)]);
        }
        if status == "active" {
            self.record_signed_in(&account, |live| {
                if let Some(hook) = self.on_signed_in.get() {
                    hook(account_id, self.pool.now());
                }
                let label = if live.label.trim().is_empty() {
                    account_id
                } else {
                    live.label.trim()
                };
                pill_router_core::events::record(
                    &self.db,
                    pill_router_core::events::NewActivityEvent::new(
                        pill_router_core::events::ActivityEventKind::SigninAlert,
                        pill_router_core::events::ActivitySeverity::Info,
                        pill_router_core::events::summary_signed_in(label),
                    )
                    .at(self.pool.now())
                    .provider(provider.as_str())
                    .account(account_id)
                    .detail(serde_json::json!({ "status": "active", "plan_tier": plan })),
                );
            })?;
        }
        // Started only once the plan above is written, so a paid plan the
        // follow-up reads is never overwritten by this sign-in's free one.
        if plan_tier_pending {
            self.spawn_workspace_tier_follow_up(
                provider,
                account_id,
                self.workspace_retry.background.clone(),
            );
        }
        Ok(SigninResult {
            account_id: account_id.to_string(),
            provider,
            status,
            plan_tier: plan,
            plan_tier_pending,
            email: cred.and_then(|c| c.email.as_deref()).and_then(clean_email),
            probe_error,
        })
    }
}

/// One background try of [`SigninManager::spawn_workspace_tier_follow_up`]:
/// whether to try again (the plan still reads as free).
async fn workspace_tier_retry(
    config: &ConfigStore,
    db: &Database,
    vault: &Vault,
    pool: &ModelPoolRouter,
    poller: &dyn QuotaPoller,
    provider: SubscriptionProvider,
    account_id: &str,
) -> bool {
    let Some(account) = config.current().account(account_id).cloned() else {
        return false;
    };
    if !account.enabled || !is_unpaid_plan(Some(&account.plan_tier)) {
        return false;
    }
    let cred = match crate::credentials::load_vault_credential(db, vault, provider, account_id) {
        Ok(Some(c)) => c,
        _ => return false,
    };
    let poll_started_at = pool.now();
    match poller.poll(&account, Some(&cred)).await {
        Ok(r) => {
            let applied = record_unless_removed(config, &account, |live| {
                apply_poll_result_at(pool, db, live, &r, Some(poll_started_at))
            });
            match applied {
                None => return false,
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    tracing::debug!(account = %account_id, error = %e, "workspace plan follow-up could not be applied");
                }
            }
            if let Some(p) = plan_tier_change(&account, r.plan_tier.as_deref()) {
                persist_plan_tiers(config, vec![(account_id.to_string(), p)]);
            }
            !r.needs_signin && is_unpaid_plan(r.plan_tier.as_deref())
        }
        Err(e) => {
            tracing::debug!(account = %account_id, error = %e, "workspace plan follow-up poll failed");
            configured(config, account_id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A manager with the Codex account `cx-1`.
    fn manager(data: &std::path::Path) -> SigninManager {
        let cfg = "[[accounts]]\nid = \"cx-1\"\nprovider = \"codex\"";
        let cfg = pill_router_core::RouterConfig::parse(cfg).unwrap();
        SigninManager::new(
            ConfigStore::new(cfg, None).unwrap(),
            Database::open_in_memory().unwrap(),
            Arc::new(Vault::new(pill_router_core::MasterKey::generate())),
            Arc::new(ModelPoolRouter::new(pill_router_core::system_clock())),
            data,
            OutboundClient::new(crate::catalog_sync::CONNECT_TIMEOUT),
            SigninSettings {
                // Of `sh`: leaves a file outside the account's home.
                muse_login_args: vec!["-c".into(), format!("touch '{}/ran'", data.display())],
                ..Default::default()
            },
            PollerRegistry::new(),
        )
    }

    /// The account goes while a flow waits to be put back.
    #[tokio::test]
    async fn a_flow_is_kept_only_while_its_account_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let m = Arc::new(manager(dir.path()));
        let start = m.start(SubscriptionProvider::Codex, "", Some("cx-1"));
        let id = start.await.unwrap().flow_id;
        let mut flows = m.flows.lock().await;
        let flow = flows.remove(&id).unwrap();
        let keep = tokio::spawn({
            let m = m.clone();
            async move { m.keep_flow("flow_1", flow).await }
        });
        // On this one thread: as far as the lock.
        tokio::task::yield_now().await;
        let gone = m.config.update(|c| {
            c.accounts.clear();
            Ok(())
        });
        gone.unwrap();
        drop(flows);
        let said = keep.await.unwrap().unwrap_err().to_string();
        assert!(said.contains("was removed during its sign-in"), "{said}");
        assert_eq!(m.pending().await, 0);
    }

    /// Removed after the sign-in looked the account up, before its login.
    #[tokio::test]
    async fn no_home_is_made_to_sign_a_removed_account_in_again() {
        let dir = tempfile::tempdir().unwrap();
        let m = manager(dir.path());
        // Never a CLI that this machine may have.
        let sh = m.config.update(|c| {
            let sh = pill_router_core::config::HarnessBinary {
                path: "sh".into(),
                args: vec![],
            };
            c.harness.binaries.insert(SubscriptionProvider::Muse, sh);
            Ok(())
        });
        sh.unwrap();
        let home = account_home(dir.path(), SubscriptionProvider::Muse, "mu-1");
        // The second time, a new account's login has got the id.
        for taken in [false, true] {
            if taken {
                std::fs::create_dir_all(&home).unwrap();
            }
            let gone = Some("mu-1".to_string());
            let start = m.start_device(
                SubscriptionProvider::Muse,
                "flow_1".into(),
                "",
                gone,
                false,
                Utc::now(),
            );
            let said = start.await.unwrap_err().to_string();
            assert!(said.contains("was removed during its sign-in"), "{said}");
            // Long enough for a delete in the background.
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            assert_eq!(home.exists(), taken);
        }
        assert!(!dir.path().join("ran").exists(), "its login ran");
    }

    #[test]
    fn muse_login_is_bare() {
        assert_eq!(SigninSettings::default().muse_login_args, ["login"]);
    }

    #[test]
    fn pkce_rfc7636_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn callback_input_forms() {
        assert_eq!(
            parse_callback_input("http://localhost:1455/auth/callback?code=abc&state=xyz").unwrap(),
            ("abc".into(), Some("xyz".into()))
        );
        assert_eq!(
            parse_callback_input("abc#xyz").unwrap(),
            ("abc".into(), Some("xyz".into()))
        );
        assert_eq!(
            parse_callback_input("  abc  ").unwrap(),
            ("abc".into(), None)
        );
        assert_eq!(
            parse_callback_input("code=a1&state=s1").unwrap(),
            ("a1".into(), Some("s1".into()))
        );
        assert!(parse_callback_input("https://x/cb?error=access_denied").is_err());
        assert!(parse_callback_input("").is_err());
    }

    #[test]
    fn a_bad_token_url_in_the_environment_is_named_without_its_value() {
        let problems = |url: &str| {
            env_token_url_problems(|k| {
                (k == "PILL_ROUTER_CODEX_OAUTH_TOKEN_URL").then(|| url.to_string())
            })
        };
        for bad in [
            "http://sso.example.test/token",
            "https://user:hunter2@sso.example.test/token",
            "https://169.254.169.254/token",
            "sso.example.test",
        ] {
            let got = problems(bad);
            assert_eq!(got.len(), 1, "{bad}: {got:?}");
            assert!(got[0].starts_with("PILL_ROUTER_CODEX_OAUTH_TOKEN_URL"));
            for part in ["example", "hunter2", "169.254"] {
                assert!(!got[0].contains(part), "{}", got[0]);
            }
        }
        for ok in [
            "https://sso.example.test/token?a=b",
            "http://localhost:9/t",
            " ",
        ] {
            assert_eq!(problems(ok), Vec::<String>::new(), "{ok}");
        }
    }

    #[test]
    fn callback_hosted_domain_reads_hd_without_changing_callback_parsing() {
        let url = "http://localhost:51121/oauth-callback?state=s1&code=c1&scope=email&hd=Workspace.Example.Invalid&prompt=consent";
        assert_eq!(
            parse_callback_input(url).unwrap(),
            ("c1".into(), Some("s1".into()))
        );
        assert_eq!(
            callback_hosted_domain(url).as_deref(),
            Some("workspace.example.invalid")
        );
        assert_eq!(
            callback_hosted_domain("?code=c1&hd=workspace.example.invalid").as_deref(),
            Some("workspace.example.invalid")
        );
        for none in [
            "http://localhost:51121/oauth-callback?code=c1&state=s1",
            "c1#s1",
            "c1",
            "",
            "http://localhost/cb?code=c1&hd=not%20a%20domain",
        ] {
            assert_eq!(callback_hosted_domain(none), None, "{none}");
        }
    }

    #[test]
    fn id_token_claims_are_read_one_by_one() {
        let claims = serde_json::json!({"email": " person@example.invalid ", "hd": "", "n": 1});
        let tok = format!("h.{}.s", b64url(claims.to_string().as_bytes()));
        assert_eq!(
            id_token_claim(&tok, "email").as_deref(),
            Some("person@example.invalid")
        );
        assert_eq!(id_token_claim(&tok, "hd"), None);
        assert_eq!(id_token_claim(&tok, "n"), None);
        assert_eq!(id_token_claim("not-a-jwt", "email"), None);
    }

    #[test]
    fn signin_results_from_older_routers_still_parse() {
        let r: SigninResult = serde_json::from_value(serde_json::json!({
            "account_id": "a", "provider": "antigravity", "status": "active",
            "plan_tier": null, "probe_error": null
        }))
        .unwrap();
        assert!(!r.plan_tier_pending);
        assert_eq!(r.email, None);
    }

    #[test]
    fn env_overrides_and_slug() {
        let s = SigninSettings::from_lookup(|k| match k {
            "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID" => Some("cid".into()),
            "PILL_ROUTER_CODEX_OAUTH_SCOPES" => Some("a b".into()),
            _ => None,
        });
        assert_eq!(s.antigravity.client_id.as_deref(), Some("cid"));
        assert_eq!(s.codex.scopes, vec!["a", "b"]);
        // Untouched providers keep their public default client.
        assert_eq!(
            s.claude_code.client_id,
            SigninSettings::default().claude_code.client_id
        );
        assert_eq!(slug("Work Laptop #2"), "work-laptop-2");
        let dbg = format!(
            "{:?}",
            SigninSettings::from_lookup(
                |k| (k == "PILL_ROUTER_CODEX_OAUTH_CLIENT_SECRET").then(|| "topsecret".into())
            )
        );
        assert!(!dbg.contains("topsecret"));
    }

    #[test]
    fn state_is_43_url_safe_chars() {
        for _ in 0..16 {
            let st = new_state();
            assert_eq!(st.len(), 43);
            assert!(
                st.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            );
        }
    }

    #[test]
    fn claude_code_defaults_match_current_cli() {
        let s = SigninSettings::default();
        let c = &s.claude_code;
        assert_eq!(c.authorize_url, "https://claude.com/cai/oauth/authorize");
        assert_eq!(c.token_url, "https://platform.claude.com/v1/oauth/token");
        assert_eq!(
            c.redirect_uri,
            "https://platform.claude.com/oauth/code/callback"
        );
        assert_eq!(
            c.client_id.as_deref(),
            Some("9d1c250a-e61b-44d9-88ed-5944d1962f5e")
        );
        assert!(c.client_secret.is_none());
        assert_eq!(c.scopes.len(), 7);
        // No Google client is ever shipped.
        assert!(s.antigravity.client_id.is_none());
        assert!(s.antigravity.client_secret.is_none());
    }

    #[test]
    fn config_overrides_defaults_and_env_overrides_config() {
        let cfg = pill_router_core::RouterConfig::parse(
            r#"
            [signin.claude_code]
            scopes = ["a", "b"]
            redirect_uri = "https://cfg.invalid/cb"
            authorize_url = "https://cfg.invalid/auth"
            token_url = "https://cfg.invalid/token"
            client_id = "cfg-cc"

            [signin.antigravity]
            client_id = "cfg-ag"
            client_secret = "cfg-ag-secret"
            "#,
        )
        .unwrap()
        .signin;
        let s = SigninSettings::from_config_and_lookup(&cfg, |_| None);
        assert_eq!(s.claude_code.scopes, vec!["a", "b"]);
        assert_eq!(s.claude_code.redirect_uri, "https://cfg.invalid/cb");
        assert_eq!(s.claude_code.authorize_url, "https://cfg.invalid/auth");
        assert_eq!(s.claude_code.token_url, "https://cfg.invalid/token");
        assert_eq!(s.claude_code.client_id.as_deref(), Some("cfg-cc"));
        assert_eq!(s.antigravity.client_id.as_deref(), Some("cfg-ag"));
        assert_eq!(
            s.antigravity.client_secret.as_ref().unwrap().expose(),
            "cfg-ag-secret"
        );
        // Unset sections keep defaults.
        assert_eq!(s.codex, SigninSettings::default().codex);

        let s = SigninSettings::from_config_and_lookup(&cfg, |k| match k {
            "PILL_ROUTER_CLAUDE_CODE_OAUTH_SCOPES" => Some("x y z".into()),
            "PILL_ROUTER_CLAUDE_CODE_OAUTH_REDIRECT_URI" => Some("https://env.invalid/cb".into()),
            "PILL_ROUTER_CLAUDE_CODE_OAUTH_AUTHORIZE_URL" => Some("https://env.invalid/a".into()),
            "PILL_ROUTER_CLAUDE_CODE_OAUTH_TOKEN_URL" => Some("https://env.invalid/t".into()),
            "PILL_ROUTER_CLAUDE_CODE_OAUTH_CLIENT_ID" => Some("env-cc".into()),
            "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET" => Some("env-ag-secret".into()),
            _ => None,
        });
        assert_eq!(s.claude_code.scopes, vec!["x", "y", "z"]);
        assert_eq!(s.claude_code.redirect_uri, "https://env.invalid/cb");
        assert_eq!(s.claude_code.authorize_url, "https://env.invalid/a");
        assert_eq!(s.claude_code.token_url, "https://env.invalid/t");
        assert_eq!(s.claude_code.client_id.as_deref(), Some("env-cc"));
        assert_eq!(s.antigravity.client_id.as_deref(), Some("cfg-ag"));
        assert_eq!(
            s.antigravity.client_secret.as_ref().unwrap().expose(),
            "env-ag-secret"
        );
        assert!(!format!("{s:?}").contains("ag-secret"));
        assert!(!serde_json::to_string(&s).unwrap().contains("ag-secret"));
    }

    #[test]
    fn readiness_reports_missing_oauth_clients() {
        let s = SigninSettings::default();
        let r = s.readiness(|_| false);
        let get = |p: SubscriptionProvider| r.iter().find(|x| x.provider == p).unwrap();
        assert!(get(SubscriptionProvider::ClaudeCode).ready);
        assert!(get(SubscriptionProvider::Codex).ready);
        let ag = get(SubscriptionProvider::Antigravity);
        assert!(!ag.ready);
        assert_eq!(
            ag.missing,
            vec![
                "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID",
                "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET"
            ]
        );
        assert_eq!(ag.config_section.as_deref(), Some("signin.antigravity"));
        assert!(ag.hint.as_ref().unwrap().contains("[signin.antigravity]"));
        let muse = get(SubscriptionProvider::Muse);
        assert!(muse.ready);
        assert_eq!(muse.kind, SigninKind::DeviceCode);
        assert!(muse.hint.is_some());
        let grok = get(SubscriptionProvider::Grok);
        assert!(grok.ready);
        assert_eq!(grok.kind, SigninKind::DeviceCode);
        assert!(
            grok.hint
                .as_ref()
                .unwrap()
                .contains("[harness.binaries.grok]")
        );

        let s = SigninSettings::from_lookup(|k| match k {
            "PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_ID" => Some("id".into()),
            _ => None,
        });
        let r = s.readiness(|p| p == SubscriptionProvider::Muse);
        let ag = r
            .iter()
            .find(|x| x.provider == SubscriptionProvider::Antigravity)
            .unwrap();
        assert_eq!(
            ag.missing,
            vec!["PILL_ROUTER_ANTIGRAVITY_OAUTH_CLIENT_SECRET"]
        );
        assert!(
            r.iter()
                .all(|x| x.provider != SubscriptionProvider::Muse || x.hint.is_none())
        );
    }

    #[test]
    fn oidc_claims_fill_account_ref() {
        assert_eq!(
            oidc_account_ref(Some(
                &serde_json::json!({"email": "u@example.invalid", "sub": "1"})
            )),
            Some("u@example.invalid".into())
        );
        assert_eq!(
            oidc_account_ref(Some(&serde_json::json!({"sub": "123"}))),
            Some("123".into())
        );
        assert_eq!(oidc_account_ref(Some(&serde_json::json!({}))), None);
    }

    #[test]
    fn jwt_claim_extraction() {
        let payload = b64url(br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc-1","chatgpt_plan_type":"pro"}}"#);
        let token = format!("h.{payload}.sig");
        let c = jwt_claims(&token).unwrap();
        assert_eq!(
            c["https://api.openai.com/auth"]["chatgpt_account_id"],
            "acc-1"
        );
    }
}
