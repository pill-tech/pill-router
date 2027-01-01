//! Strongly typed router configuration with validated, atomic hot reload.
//!
//! In-flight requests hold an `Arc<RouterConfig>` snapshot taken when they
//! started. Reloads publish a new `Arc` through a `tokio::sync::watch` channel,
//! so a reload never mutates the configuration under a running stream.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::watch;

use crate::catalog::glob_match;
use crate::error::{CoreError, CoreResult};
use crate::grants::ResetPolicyConfig;
use crate::netguard::{Destination, Refusal, is_loopback_host};
use crate::provider::{ApiDialect, SubscriptionProvider};
use crate::routing::{ModelRoute, RouteTier, TierTarget};
use crate::secret::SecretString;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct RouterConfig {
    pub server: ServerConfig,
    pub auth: AuthConfig,
    pub vault: VaultConfig,
    pub harness: HarnessConfig,
    pub acp: AcpConfig,
    pub affinity: AffinityConfig,
    pub planner: PlannerConfig,
    pub pollers: PollerConfig,
    pub reset_policy: ResetPolicyConfig,
    pub accounts: Vec<AccountConfig>,
    pub api_providers: Vec<ApiProviderConfig>,
    pub models: Vec<ModelRoute>,
    /// Dynamic model catalog: discovered models and day-0 wildcard routes.
    #[serde(skip_serializing_if = "CatalogConfig::is_default")]
    pub catalog: CatalogConfig,
    /// OAuth client overrides for remote sign-in (`[signin.<provider>]`).
    #[serde(skip_serializing_if = "SigninConfig::is_empty")]
    pub signin: SigninConfig,
    /// Account health detection, enforcement and validation probes
    /// (`[health]`).
    #[serde(skip_serializing_if = "crate::account_health::HealthConfig::is_default")]
    pub health: crate::account_health::HealthConfig,
    /// Per subscription provider settings (`[subscriptions.<provider>]`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub subscriptions: BTreeMap<SubscriptionProvider, SubscriptionSettings>,
    /// Display-only quota estimates for plans that report none
    /// (`[estimates]`). Never read by routing, locks, health or
    /// auto-consume.
    #[serde(skip_serializing_if = "EstimatesConfig::is_default")]
    pub estimates: EstimatesConfig,
    /// Sound generation through pooled Codex accounts (`[sound]`).
    #[serde(skip_serializing_if = "SoundConfig::is_default")]
    pub sound: SoundConfig,
}

/// `[sound]`: the `/v1/mcp/sound` endpoint (OpenAI Sound through Codex HTTP
/// OAuth accounts). Off by default; every field is read live.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SoundConfig {
    pub enabled: bool,
    /// Longest a tool call waits before it answers `pending`.
    pub reply_wait_secs: u64,
    /// Longest one render may take, its background part included.
    pub render_timeout_secs: u64,
    /// Renders running at once, across all accounts and keys.
    pub max_concurrent_renders: usize,
    /// Renders remembered at once (in memory; the oldest finished one goes
    /// first).
    pub max_tasks: usize,
    /// How long a render stays available after it was asked for.
    pub task_ttl_secs: u64,
}

impl Default for SoundConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            // Common MCP clients give up on a call after 60 s.
            reply_wait_secs: 50,
            render_timeout_secs: 960,
            max_concurrent_renders: 4,
            max_tasks: 1000,
            task_ttl_secs: 86_400,
        }
    }
}

impl SoundConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> CoreResult<()> {
        for (name, value, max) in [
            ("reply_wait_secs", self.reply_wait_secs, 600),
            ("render_timeout_secs", self.render_timeout_secs, 3600),
            (
                "max_concurrent_renders",
                self.max_concurrent_renders as u64,
                64,
            ),
            ("max_tasks", self.max_tasks as u64, 10_000),
            ("task_ttl_secs", self.task_ttl_secs, 604_800),
        ] {
            if !(1..=max).contains(&value) {
                return Err(CoreError::Config(format!(
                    "sound.{name} must be 1..={max}, got {value}"
                )));
            }
        }
        Ok(())
    }
}

/// `[estimates]`: quota estimates shown where a plan reports no quota.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct EstimatesConfig {
    /// `[estimates.workspace_team]`: Google Workspace Team (`ws-*`) seats,
    /// estimated per Workspace domain pool. Absent: off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_team: Option<WorkspaceTeamEstimates>,
}

impl EstimatesConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The Workspace Team estimates when the section exists and is enabled.
    pub fn workspace_team_enabled(&self) -> Option<&WorkspaceTeamEstimates> {
        self.workspace_team.as_ref().filter(|w| w.enabled)
    }

    pub fn validate(&self) -> CoreResult<()> {
        match &self.workspace_team {
            Some(w) => w.validate(),
            None => Ok(()),
        }
    }
}

/// Shortest and longest estimated short window, in hours.
pub const TEAM_SHORT_WINDOW_HOURS: std::ops::RangeInclusive<u32> = 1..=24;
/// Longest `weekly_lock_min_hours`, in hours (30 days).
pub const TEAM_WEEKLY_LOCK_MAX_HOURS: u32 = 720;

/// `[estimates.workspace_team]`: estimated token budgets of Workspace Team
/// domain pools. Every seat of one Workspace domain draws on one pool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceTeamEstimates {
    /// Default `true` once the section exists.
    pub enabled: bool,
    /// Length of the short window, in hours (`1..=24`, default 5).
    pub short_window_hours: u32,
    /// A hard lock this long or longer (from rejection to its end) is a
    /// weekly limit; a shorter one is a short-window limit (default 144: a
    /// hard lock of 6 days or more is a weekly limit, with margin under a
    /// "7 days" reset measured a moment short).
    pub weekly_lock_min_hours: u32,
    /// USD per million tokens used to price the budgets for the forecast;
    /// `0` derives it from the pool's own priced use.
    pub usd_per_mtok: f64,
    /// Named token budgets (`[estimates.workspace_team.profiles.<name>]`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, TeamEstimateProfile>,
    /// Plan tier to profile name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tiers: BTreeMap<String, String>,
    /// Workspace domain to profile name (wins over `tiers`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub domains: BTreeMap<String, String>,
}

impl Default for WorkspaceTeamEstimates {
    fn default() -> Self {
        Self {
            enabled: true,
            short_window_hours: 5,
            weekly_lock_min_hours: 144,
            usd_per_mtok: 0.0,
            profiles: BTreeMap::new(),
            tiers: BTreeMap::new(),
            domains: BTreeMap::new(),
        }
    }
}

/// One estimated budget of a whole domain pool, in tokens
/// (`input + cache_read + cache_write + output`). Either may be left out.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default, deny_unknown_fields)]
pub struct TeamEstimateProfile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_window_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weekly_tokens: Option<u64>,
}

/// A domain or plan tier key as estimates match it: trimmed, lowercase
/// (as account health compares them).
pub fn estimate_key(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

impl WorkspaceTeamEstimates {
    pub fn validate(&self) -> CoreResult<()> {
        let bad = |m: String| Err(CoreError::Config(format!("[estimates.workspace_team] {m}")));
        if !TEAM_SHORT_WINDOW_HOURS.contains(&self.short_window_hours) {
            return bad(format!(
                "short_window_hours must be {}..={}",
                TEAM_SHORT_WINDOW_HOURS.start(),
                TEAM_SHORT_WINDOW_HOURS.end()
            ));
        }
        if self.weekly_lock_min_hours <= self.short_window_hours
            || self.weekly_lock_min_hours > TEAM_WEEKLY_LOCK_MAX_HOURS
        {
            return bad(format!(
                "weekly_lock_min_hours must be above short_window_hours and at most {TEAM_WEEKLY_LOCK_MAX_HOURS}"
            ));
        }
        if !self.usd_per_mtok.is_finite() || self.usd_per_mtok < 0.0 {
            return bad("usd_per_mtok must be a finite number >= 0".into());
        }
        for (name, p) in &self.profiles {
            if name.trim().is_empty() {
                return bad("profile names must not be empty".into());
            }
            if p.short_window_tokens.is_none() && p.weekly_tokens.is_none() {
                return bad(format!(
                    "profile `{name}` needs short_window_tokens or weekly_tokens"
                ));
            }
            if p.short_window_tokens == Some(0) || p.weekly_tokens == Some(0) {
                return bad(format!("profile `{name}` token budgets must be > 0"));
            }
        }
        for (what, map) in [("tiers", &self.tiers), ("domains", &self.domains)] {
            let mut seen = BTreeSet::new();
            for (key, profile) in map {
                let k = estimate_key(key);
                if k.is_empty() {
                    return bad(format!("{what} keys must not be empty"));
                }
                if !seen.insert(k) {
                    return bad(format!("{what} lists `{key}` twice"));
                }
                if !self.profiles.contains_key(profile) {
                    return bad(format!(
                        "{what}.\"{key}\" names unknown profile `{profile}`"
                    ));
                }
            }
        }
        Ok(())
    }

    /// The profile name for Workspace `domain` (already [`estimate_key`]ed),
    /// else for plan tier `tier`.
    pub fn profile_for(&self, domain: &str, tier: &str) -> Option<&str> {
        fn find<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
            map.iter()
                .find(|(k, _)| estimate_key(k) == key)
                .map(|(_, v)| v.as_str())
        }
        find(&self.domains, domain).or_else(|| find(&self.tiers, &estimate_key(tier)))
    }
}

/// `[subscriptions.<provider>]`: settings shared by one provider's accounts.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct SubscriptionSettings {
    /// Verified input modalities of this provider's accounts, keyed by
    /// model glob (overrides the route's `input_modalities`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub input_modalities: crate::modality::ModalityOverrides,
    /// Verified input modalities of this provider's accounts when served
    /// through their ACP harness, keyed by model glob. Separate from
    /// `input_modalities` (HTTP OAuth): absent, a harness takes text and
    /// images only.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub acp_input_modalities: crate::modality::ModalityOverrides,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: String,
    pub data_dir: PathBuf,
    /// Externally reachable base URL (used for OAuth callbacks and MCP configs).
    pub public_url: Option<String>,
    /// Max seconds to wait for in-flight streams on shutdown (a stop, a
    /// `--hard` upgrade), and what is left of a hot swap's drain once a stop
    /// reaches the old process. Read at start.
    pub drain_timeout_secs: u64,
    /// Max seconds each request gets to finish on the old process after a hot
    /// swap (`pill-router upgrade`) handed the socket over (default 120,
    /// 1..=3600): counted from the handover, or from its own start for a
    /// request a kept-alive connection still brings during the drain. So the
    /// old process can stay for up to twice as long. Read when the swap
    /// commits, so a reload applies to the next swap. A stop during the drain
    /// cuts what is left to `drain_timeout_secs`.
    pub swap_drain_timeout_secs: u64,
    /// Extra `Host` values (host or host:port) accepted besides loopback and
    /// the `public_url` host. Guards against DNS rebinding.
    pub allowed_hosts: Vec<String>,
    /// Allow `/acp` ingress on a non-loopback bind even when `auth.api = none`.
    /// ACP ingress grants harness-level execution; leave this off.
    pub allow_insecure_remote: bool,
    /// Max request body for `/v1/*` data-plane routes (default 64 MiB).
    pub max_body_bytes: usize,
    /// Request-wide cap, in seconds, on the time to first output across
    /// every failover attempt of one routed `/v1` request: messages, chat
    /// completions, responses, compact and search (default 540). It clamps
    /// each attempt's own first-progress budget and every wait before an
    /// attempt (media prefetch included); once it passes with nothing sent,
    /// the router stops failing over and answers a retryable `504`.
    /// `/v1/images/generations` is covered too: past it, no further
    /// provider, key or harness turn starts, but a generation already in
    /// flight is never cut and runs to its own timeout. `0` turns it off, as
    /// does a value too large to represent.
    pub first_output_deadline_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8317".to_string(),
            data_dir: PathBuf::from("data"),
            public_url: None,
            drain_timeout_secs: 30,
            swap_drain_timeout_secs: DEFAULT_SWAP_DRAIN_TIMEOUT_SECS,
            allowed_hosts: Vec::new(),
            allow_insecure_remote: false,
            max_body_bytes: 64 * 1024 * 1024,
            first_output_deadline_secs: DEFAULT_FIRST_OUTPUT_DEADLINE_SECS,
        }
    }
}

/// Default [`ServerConfig::swap_drain_timeout_secs`]: long enough for a slow
/// non-streaming harness reply in flight at a hot swap to finish on the old
/// process.
pub const DEFAULT_SWAP_DRAIN_TIMEOUT_SECS: u64 = 120;

/// Largest [`ServerConfig::swap_drain_timeout_secs`] accepted.
pub const MAX_SWAP_DRAIN_TIMEOUT_SECS: u64 = 3600;

/// Default [`ServerConfig::first_output_deadline_secs`]: 60 s under the
/// common 600 s client timeouts (Anthropic and OpenAI SDKs, turn-silence
/// watchdogs), so the client gets the router's own answer before it gives up.
pub const DEFAULT_FIRST_OUTPUT_DEADLINE_SECS: u64 = 540;

impl ServerConfig {
    /// Whether `bind` is a loopback address (`127.0.0.0/8`, `::1`, `localhost`).
    pub fn binds_loopback(&self) -> bool {
        is_loopback_bind(&self.bind)
    }

    pub fn layout(&self) -> crate::layout::DataLayout {
        crate::layout::DataLayout::of(&self.data_dir)
    }
}

/// Whether a `host:port` bind string is loopback-only.
pub fn is_loopback_bind(bind: &str) -> bool {
    let host = if let Some(rest) = bind.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        match bind.rsplit_once(':') {
            Some((h, _)) if !h.contains(':') => h,
            Some(_) => bind,
            None => bind,
        }
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// ACP ingress (`/acp`, `/acp/ws`) behaviour.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AcpConfig {
    /// Honour the client-supplied `cwd` on `session/new`. Off by default:
    /// sessions run in a fresh per-session scratch directory outside `data_dir`.
    /// Even when on, a `cwd` inside `data_dir` is always refused.
    pub allow_client_cwd: bool,
    /// Parent of per-session scratch dirs. Default: a private per-user dir,
    /// `$XDG_RUNTIME_DIR/pill-router-sessions` or `<tmp>/pill-router-sessions-<user>`
    /// (always outside `data_dir`; a symlinked or foreign-owned root is refused).
    pub scratch_dir: Option<PathBuf>,
    /// Max seconds one headless HTTP `/v1/*` -> ACP prompt may run.
    pub prompt_timeout_secs: u64,
    /// Max harness sessions open at once on one account (each can hold a
    /// harness worker process, e.g. one `claude` per Claude Code session).
    /// A full account is skipped for the next candidate; a session with no
    /// other candidate waits for a slot (pinned `/v1` requests never wait:
    /// the proxy moves to its next account). `0` = unlimited.
    pub max_concurrent_sessions_per_account: usize,
    /// Stop a harness that has had no open session for this long; the next
    /// session starts a fresh one. `0` = never.
    pub idle_harness_ttl_secs: u64,
    /// Replace a harness after it has served this many sessions (it finishes
    /// the ones still open first). `0` = never.
    pub max_sessions_per_harness: u64,
    /// Replace a harness once this many of its sessions could not be closed
    /// (a harness without `session/close`, failed closes): it drains and
    /// stops once unused. Below the cap a harness without `session/close`
    /// stays warm (the idle TTL still stops it). A harness whose close failed
    /// or whose `session/new` went unanswered is stopped as soon as it is
    /// unused, whatever the cap. `0` = no cap.
    pub max_unclosed_sessions_per_harness: u64,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            allow_client_cwd: false,
            scratch_dir: None,
            prompt_timeout_secs: 600,
            max_concurrent_sessions_per_account: 16,
            idle_harness_ttl_secs: 300,
            max_sessions_per_harness: 64,
            max_unclosed_sessions_per_harness: 4,
        }
    }
}

impl AcpConfig {
    pub fn scratch_root(&self) -> PathBuf {
        if let Some(d) = &self.scratch_dir {
            return d.clone();
        }
        if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let run = PathBuf::from(run);
            if run.is_absolute() {
                return run.join("pill-router-sessions");
            }
        }
        let user: String = ["USER", "LOGNAME", "USERNAME"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "default".into())
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        std::env::temp_dir().join(format!("pill-router-sessions-{user}"))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ApiAuthMode {
    #[default]
    None,
    ApiKeys,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PortalAuthMode {
    #[default]
    None,
    Password,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpAuthMode {
    #[default]
    None,
    BearerTokens,
}

/// Three fully independent auth toggles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct AuthConfig {
    pub api: ApiAuthMode,
    pub portal: PortalAuthMode,
    pub mcp: McpAuthMode,
    /// With `mcp = bearer_tokens`, also accept unrestricted, unexpired
    /// data-plane API keys (no `allowed_models`) on `/mcp`, with `read_only`
    /// scope. Model-restricted keys are always refused there (401). With
    /// `mcp = none`, `/mcp` checks no credential at all.
    pub mcp_accept_api_keys: bool,
    /// With `portal = password` and `mcp = none`, unauthenticated `/mcp`
    /// callers are `read_only` unless this is explicitly set.
    pub mcp_open_admin: bool,
    /// Portal session lifetime in hours.
    pub portal_session_hours: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct VaultConfig {
    /// Try the OS keychain (`pill-router-master-key`) before the keyfile.
    pub use_keychain: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HarnessBinary {
    pub path: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct HarnessConfig {
    /// Override binary + args per provider (mock harnesses in tests, custom installs).
    pub binaries: BTreeMap<SubscriptionProvider, HarnessBinary>,
    /// Max seconds to wait for the first output before treating a session as stalled.
    pub first_output_timeout_secs: Option<u64>,
}

impl HarnessConfig {
    /// The harness to launch for `provider` (see [`resolve_harness_binary`]).
    pub fn binary_for(&self, provider: SubscriptionProvider) -> HarnessBinary {
        resolve_harness_binary(
            provider,
            self.binaries.get(&provider),
            |k| std::env::var(k).ok(),
            std::env::var_os("PATH").as_deref(),
        )
    }
}

/// Resolve the harness binary for `provider`:
///
/// 1. `[harness.binaries.<provider>]` from the config, verbatim;
/// 2. the provider's environment override (e.g. `ANTIGRAVITY_ACP_EXECUTABLE`);
/// 3. the first of the provider's candidate names found on `path`;
/// 4. the primary default name, so a missing binary fails with a clear name.
pub fn resolve_harness_binary(
    provider: SubscriptionProvider,
    configured: Option<&HarnessBinary>,
    env: impl Fn(&str) -> Option<String>,
    path: Option<&std::ffi::OsStr>,
) -> HarnessBinary {
    if let Some(b) = configured {
        return b.clone();
    }
    let args = provider.default_harness_args();
    if let Some(v) = provider
        .harness_binary_env()
        .and_then(&env)
        .filter(|v| !v.trim().is_empty())
    {
        return HarnessBinary { path: v, args };
    }
    let found = provider
        .harness_binary_candidates()
        .iter()
        .find_map(|name| find_on_path(name, path));
    HarnessBinary {
        path: found
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| provider.default_harness_binary().to_string()),
        args,
    }
}

/// `bin` itself when it is a path to a file, else the first `path` entry holding it.
pub fn find_on_path(bin: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    std::env::split_paths(path?)
        .map(|d| d.join(bin))
        .find(|c| c.is_file())
}

/// OAuth client overrides for one sign-in provider. Every field is optional;
/// unset fields keep the built-in default (environment variables win over both).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SigninProviderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Kept in the 0600 config file only; redacted from every other output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SecretString>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorize_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
}

impl SigninProviderConfig {
    /// The configured client secret, ignoring empty and redaction-marker values.
    pub fn secret(&self) -> Option<&SecretString> {
        self.client_secret
            .as_ref()
            .filter(|s| !s.expose().trim().is_empty() && s.expose() != crate::secret::REDACTED)
    }
}

/// `[signin]`: per-provider OAuth client overrides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct SigninConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_code: Option<SigninProviderConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex: Option<SigninProviderConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity: Option<SigninProviderConfig>,
}

impl SigninConfig {
    pub fn is_empty(&self) -> bool {
        self.claude_code.is_none() && self.codex.is_none() && self.antigravity.is_none()
    }

    /// Overrides for an OAuth provider (`None` for Muse and Grok, or when unset).
    pub fn provider(&self, provider: SubscriptionProvider) -> Option<&SigninProviderConfig> {
        match provider {
            SubscriptionProvider::ClaudeCode => self.claude_code.as_ref(),
            SubscriptionProvider::Codex => self.codex.as_ref(),
            SubscriptionProvider::Antigravity => self.antigravity.as_ref(),
            SubscriptionProvider::Muse | SubscriptionProvider::Grok => None,
        }
    }

    /// `(provider key, overrides)` of every configured provider.
    fn providers(&self) -> impl Iterator<Item = (&'static str, &SigninProviderConfig)> {
        [
            ("claude_code", &self.claude_code),
            ("codex", &self.codex),
            ("antigravity", &self.antigravity),
        ]
        .into_iter()
        .filter_map(|(k, p)| p.as_ref().map(|p| (k, p)))
    }

    /// `(provider key, secret)` for every configured client secret.
    fn client_secrets(&self) -> Vec<(&'static str, &SecretString)> {
        self.providers()
            .filter_map(|(k, p)| p.secret().map(|s| (k, s)))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AffinityConfig {
    /// Max time to wait on a transiently locked sticky account before failing over.
    pub short_lock_wait_ms: u64,
    /// Idle time after which a sticky session binding is forgotten.
    pub session_ttl_secs: u64,
    /// Sliding idle window in which a session's prompt cache is treated as
    /// warm: the session stays on its account even when the planner now
    /// prefers another. Past it (but within `session_ttl_secs`) the session
    /// moves to the preferred account at its next request.
    pub warm_cache_ttl_secs: u64,
    /// When a warm session on a Claude Code seat must leave its account,
    /// prefer another seat of the same Anthropic organization (which shares
    /// its prompt cache). Never crosses routing priority bands or planner
    /// hints; cold sessions and plan refusals are never steered.
    pub prefer_same_org_failover: bool,
    /// For the quota-reset strategies, accounts whose 5h window has less than
    /// this percentage left go after healthier accounts of the same priority
    /// band for new, cold-rotated and failed-over sessions. Warm sessions
    /// stay on their account. `0` turns it off.
    pub five_hour_headroom_floor_pct: f64,
    /// For the quota-reset strategies, accounts already holding this many warm
    /// sessions go after less loaded accounts of the same priority band, in
    /// buckets of this size. Warm sessions stay on their account. `0` turns
    /// it off.
    pub max_warm_sessions_per_account: usize,
}

impl Default for AffinityConfig {
    fn default() -> Self {
        Self {
            short_lock_wait_ms: 8_000,
            session_ttl_secs: 3_600,
            warm_cache_ttl_secs: 600,
            prefer_same_org_failover: true,
            five_hour_headroom_floor_pct: 15.0,
            max_warm_sessions_per_account: 12,
        }
    }
}

impl AffinityConfig {
    /// `warm_cache_ttl_secs` clamped to `1..=session_ttl_secs`.
    pub fn effective_warm_cache_ttl_secs(&self) -> u64 {
        self.warm_cache_ttl_secs
            .clamp(1, self.session_ttl_secs.max(1))
    }

    /// `five_hour_headroom_floor_pct` clamped to `0..=100` (NaN and negative
    /// values turn the floor off).
    pub fn effective_five_hour_headroom_floor_pct(&self) -> f64 {
        let f = self.five_hour_headroom_floor_pct;
        if f.is_nan() || f <= 0.0 {
            0.0
        } else {
            f.min(100.0)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PlannerConfig {
    pub horizon_days: u32,
    pub beam_width: usize,
    /// Value of one recovered working hour (USD) in the objective.
    pub value_per_hour_usd: f64,
    /// Paid API spillover (USD) per provider-day that still counts as
    /// working hours kept in the value report (the work went on, on the
    /// fallback). It no longer gates a reset: resets are spent just in time
    /// when a pool runs out, paid fallback or not.
    pub fallback_threshold_usd: f64,
    pub interval_secs: u64,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            horizon_days: 14,
            beam_width: 24,
            value_per_hour_usd: 5.0,
            fallback_threshold_usd: 1.0,
            interval_secs: 300,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PollerConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub anthropic_base_url: String,
    pub openai_base_url: String,
    /// The plan endpoint a Grok account with `http_oauth_enabled` is asked at
    /// (`/v1/responses`). Its access token goes nowhere else.
    pub grok_base_url: String,
    /// Optional official Antigravity status probe (e.g. a CLI subcommand that
    /// prints quota JSON). When set it is the only Antigravity quota source.
    /// Antigravity completions are ACP-only; quota is otherwise read from the
    /// read-only Cloud Code quota summary, then from an ACP probe.
    pub antigravity_status_command: Option<HarnessBinary>,
    /// Read Antigravity quota from Google's read-only Cloud Code quota summary
    /// (`retrieveUserQuotaSummary` / `loadCodeAssist`) before the ACP probe,
    /// and set up an account's Cloud Code project when it has none
    /// (`loadCodeAssist`, then `onboardUser` for an account on a managed tier;
    /// `onboardUser` enrols the Google account in that tier). Never used for
    /// completions. `false` makes no Cloud Code call at all: the ACP probe
    /// (which never sees the weekly windows) is the only quota source, and an
    /// account without a stored project shows an error and gets no grants.
    #[serde(default = "default_true")]
    pub antigravity_quota_summary: bool,
    /// Also read per-model quota (`/v1internal:retrieveUserQuota`) for
    /// accounts on a Google Workspace plan (`ws-*`), whose quota summary
    /// reports no Gemini window. Read-only, on the normal poll, only from
    /// each endpoint whose `loadCodeAssist` named the Workspace plan, and only while
    /// `antigravity_quota_summary` is on. Gemini windows it reports become the
    /// account's real usage and reset; third-party models stay off the plan.
    /// On by default; `false` keeps Workspace plans unmetered.
    #[serde(default = "default_true")]
    pub antigravity_workspace_user_quota: bool,
    /// Base URL of the Cloud Code endpoint Antigravity quota and projects are
    /// read from (`/v1internal:retrieveUserQuotaSummary`,
    /// `/v1internal:loadCodeAssist`, `/v1internal:onboardUser`).
    /// Unset queries both of Google's endpoints and merges their answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_quota_base_url: Option<String>,
    /// `user-agent` sent with Antigravity quota requests. Unset or blank uses
    /// the built-in Antigravity hub user agent (older hub versions are not
    /// shown every quota group).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_user_agent: Option<String>,
    /// `user-agent` sent to Anthropic's OAuth usage, profile and reset
    /// endpoints. Unset or blank uses the built-in Claude CLI user agent;
    /// override it when Anthropic starts gating banked resets on a newer CLI
    /// version (the usage endpoint then answers `ineligible_reason: "surface"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_user_agent: Option<String>,
    /// Codex CLI version reported to the Codex model list (the
    /// `client_version` query and the `codex_cli_rs/<version>` user agent).
    /// The list hides models whose minimum client version is newer, so raise
    /// it when new Codex models do not appear. Unset or blank uses the
    /// built-in version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_client_version: Option<String>,
}

/// Longest `pollers.codex_client_version` accepted.
pub const MAX_CODEX_CLIENT_VERSION_LEN: usize = 64;

impl Default for PollerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: 300,
            anthropic_base_url: "https://api.anthropic.com".to_string(),
            openai_base_url: "https://chatgpt.com".to_string(),
            grok_base_url: "https://cli-chat-proxy.grok.com".to_string(),
            antigravity_status_command: None,
            antigravity_quota_summary: true,
            antigravity_workspace_user_quota: true,
            anthropic_user_agent: None,
            codex_client_version: None,
            antigravity_quota_base_url: None,
            antigravity_user_agent: None,
        }
    }
}

/// `[catalog]`: the dynamic model catalog.
///
/// Explicit `[[models]]` always win. Models discovered from providers come
/// next (kept in storage, never written to the config file), then wildcard
/// routes, which are matched at request time only and never listed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CatalogConfig {
    /// Route discovered models and wildcards. Off: only `[[models]]` route.
    pub enabled: bool,
    /// How often providers are asked for their model lists.
    pub poll_interval_secs: u64,
    /// A discovered model not seen again for this long stops routing.
    pub stale_ttl_secs: u64,
    /// How long a model an upstream definitively does not know is refused
    /// without asking the upstream again (wildcard routes only). `0` = never.
    pub negative_cache_ttl_secs: u64,
    /// Route unconfigured `gpt-*`, `claude-*`, `gemini-*` and `muse-*`
    /// models to their subscription provider when it has an enabled account.
    pub wildcard_enabled: bool,
    /// Look models up in the public models.dev file when the portal asks
    /// (`GET /api/model-directory`). Off: the file is never fetched.
    #[serde(skip_serializing_if = "is_true")]
    pub models_dev: bool,
    /// Exact names removed from the shared model list: no discovered and no
    /// wildcard route serves them. An explicit `[[models]]` name or alias
    /// still does. At most [`MAX_REMOVED_MODELS`].
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub removed_models: BTreeSet<String>,
    /// Custom wildcard routes, matched in order before the built-in ones.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub wildcards: Vec<WildcardRoute>,
}

/// Most names `catalog.removed_models` holds.
pub const MAX_REMOVED_MODELS: usize = 5000;
/// Longest name in `catalog.removed_models`, in characters.
pub const MAX_REMOVED_MODEL_CHARS: usize = 256;
/// Longest `display_name` of a route, in characters.
pub const MAX_ROUTE_DISPLAY_NAME_CHARS: usize = 128;
/// Largest `context_window` of a route, in tokens.
pub const MAX_CONTEXT_WINDOW: u64 = 100_000_000;

impl Default for CatalogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_secs: 900,
            stale_ttl_secs: 86_400,
            negative_cache_ttl_secs: 300,
            wildcard_enabled: true,
            models_dev: true,
            removed_models: BTreeSet::new(),
            wildcards: Vec::new(),
        }
    }
}

impl CatalogConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether `model` was removed from the shared list (an exact name).
    pub fn is_removed(&self, model: &str) -> bool {
        self.removed_models.contains(model)
    }
}

/// A wildcard route: requests for any model matching `pattern` (`*` matches
/// any run of characters, ASCII case-insensitive) use `tiers`. Subscription
/// tiers without a `harness_model` select the requested model in the harness.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WildcardRoute {
    pub pattern: String,
    #[serde(default)]
    pub image_generation: bool,
    pub tiers: Vec<RouteTier>,
}

/// `[api_providers.discovery]`: opt-in model discovery for one API provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct ApiProviderDiscoveryConfig {
    /// Route models this provider lists. Off by default: a paid API never
    /// serves a model nobody configured unless asked to.
    pub enabled: bool,
    /// Globs a discovered model must match (empty: every model).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
    /// Globs that drop a discovered model (checked after `include`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Path of the provider's model list, relative to `base_url`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_path: Option<String>,
}

impl ApiProviderDiscoveryConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Whether `include` / `exclude` let `model` through.
    pub fn accepts(&self, model: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|g| glob_match(g, model)))
            && !self.exclude.iter().any(|g| glob_match(g, model))
    }
}

/// A pooled subscription account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AccountConfig {
    pub id: String,
    pub provider: SubscriptionProvider,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Opt-in raw HTTP OAuth execution (Claude Code, Codex and Grok only; for
    /// Grok at the owner's risk: xAI has not said that it may be done).
    #[serde(default)]
    pub http_oauth_enabled: bool,
    /// Plan tier, e.g. `pro`, `max_5x`, `max_20x`, `plus`, `business`.
    #[serde(default)]
    pub plan_tier: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_weight")]
    pub weight: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ParamTransforms {
    /// Strip thinking/reasoning request fields the upstream rejects (Gemini compat layers).
    pub strip_thinking_fields: bool,
    /// Force `service_tier` to this value (e.g. `default`) on every request.
    /// On OpenAI chat/Responses providers it wins over a requested speed:
    /// `x-pill-router-speed` reports the enforced tier (with
    /// `speed_downgraded` when that is slower than the one asked for), and a
    /// 400 or 429 about it is never retried without it. On Anthropic
    /// providers it sets Anthropic's own `service_tier` (capacity), not
    /// `speed`: a requested fast still maps to `speed` there. Ignored for
    /// Gemini.
    pub enforce_service_tier: Option<String>,
    /// Upstream cannot fetch remote image URLs; inline them as base64 first.
    /// An OpenAI Responses body (a turn or a compaction) is otherwise sent as
    /// the client wrote it; a chat or an Anthropic one is rebuilt. Never in a
    /// web search (`/v1/alpha/search`).
    pub inline_remote_images: bool,
    /// Extra top-level body fields to drop.
    pub drop_fields: Vec<String>,
    /// Cap the number of `tool_calls` in a single assistant message sent to
    /// OpenAI Chat-compatible upstreams. Oversized assistant messages are split
    /// into consecutive chunks, each immediately followed by its matching
    /// `role: "tool"` results. Every chunk repeats the message's
    /// `reasoning_content`, if it has one, for every client and whatever
    /// `send_reasoning_content` says. `None` or `Some(0)` disables splitting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_calls_per_message: Option<usize>,
    /// OpenAI Chat providers: send a Responses client's earlier reasoning back
    /// as `reasoning_content` on the assistant messages. DeepSeek and Kimi
    /// want it in a tool loop; a strict host refuses the unknown field.
    #[serde(default, skip_serializing_if = "is_false")]
    pub send_reasoning_content: bool,
    /// OpenAI Chat providers: what `response_format` each upstream model
    /// takes, by its upstream id (`"*"`: every model not listed). A Responses
    /// client's `text.format` is sent as that. A model with no entry is sent
    /// none: support differs by provider and model, and a host may refuse the
    /// field or ignore it without a word.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_format: BTreeMap<String, ResponseFormat>,
}

impl ParamTransforms {
    /// What `response_format` upstream model `upstream_model` takes: its own
    /// entry, else that of `"*"`.
    pub fn response_format_for(&self, upstream_model: &str) -> Option<ResponseFormat> {
        self.response_format
            .get(upstream_model)
            .or_else(|| self.response_format.get("*"))
            .copied()
    }
}

/// The strictest `response_format` a Chat model takes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// A JSON schema, and JSON mode.
    JsonSchema,
    /// JSON mode alone: a client's schema goes in the system message.
    JsonObject,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BreakerConfig {
    pub failure_threshold: u32,
    pub cooldown_secs: u64,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            cooldown_secs: 30,
        }
    }
}

/// USD per 1M tokens.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Pricing {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    pub cache_read_per_mtok: f64,
    pub cache_write_per_mtok: f64,
    /// USD per generated image.
    pub per_image: f64,
}

impl Pricing {
    pub fn blended_per_mtok(&self) -> f64 {
        // 3:1 input:output blend, the typical agentic mix.
        (self.input_per_mtok * 3.0 + self.output_per_mtok) / 4.0
    }

    /// Whether any price is set: with all at 0 the provider bills nothing.
    pub fn is_priced(&self) -> bool {
        [
            self.input_per_mtok,
            self.output_per_mtok,
            self.cache_read_per_mtok,
            self.cache_write_per_mtok,
            self.per_image,
        ]
        .iter()
        .any(|p| *p > 0.0)
    }
}

/// A custom API provider (1..N per router).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiProviderConfig {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub dialect: ApiDialect,
    pub base_url: String,
    /// Bootstrap keys accepted from the config file. Imported into the vault on
    /// startup and never written back out.
    #[serde(default, skip_serializing)]
    pub api_keys: Vec<SecretString>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// canonical model -> upstream model id.
    #[serde(default)]
    pub model_aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub transforms: ParamTransforms,
    #[serde(default = "default_retry_statuses")]
    pub retry_statuses: Vec<u16>,
    #[serde(default)]
    pub breaker: BreakerConfig,
    #[serde(default)]
    pub daily_cap_usd: Option<f64>,
    #[serde(default)]
    pub monthly_cap_usd: Option<f64>,
    #[serde(default = "default_weight")]
    pub weight: u32,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub pricing: Pricing,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(
        default,
        skip_serializing_if = "ApiProviderDiscoveryConfig::is_default"
    )]
    pub discovery: ApiProviderDiscoveryConfig,
    /// Verified input modalities on this provider, keyed by model glob
    /// (overrides the route's `input_modalities`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub input_modalities: crate::modality::ModalityOverrides,
    /// Whether requests holding provider file ids (`file_id`) may go to
    /// this provider. The router has no files proxy, so an id belongs to an
    /// upload made on one provider: set this only on the provider that
    /// issued the ids. Default `false`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file_ids: bool,
    /// Which network the provider's address was on when it was last saved
    /// (set by the save, never by its caller). A `public` provider is refused
    /// once its name leads to a local address, until it is saved again.
    /// Unset (written by hand, or saved before the mark existed): not held
    /// to either.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_network"
    )]
    pub network: Option<ProviderNetwork>,
}

/// See [`ApiProviderConfig::network`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderNetwork {
    /// This machine, a private network or a tailnet.
    Local,
    Public,
}

/// A mark that is neither word reads as `public`, the stricter one: it must
/// not keep the router from starting.
fn deserialize_network<'de, D>(d: D) -> Result<Option<ProviderNetwork>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    Ok(raw.filter(|v| !v.is_null()).map(|v| {
        if v.as_str() == Some("local") {
            ProviderNetwork::Local
        } else {
            ProviderNetwork::Public
        }
    }))
}

fn is_true(b: &bool) -> bool {
    *b
}
fn is_false(b: &bool) -> bool {
    !*b
}

impl ApiProviderConfig {
    /// What a request to this provider may reach.
    pub fn destination(&self) -> Destination {
        match self.network {
            Some(ProviderNetwork::Public) => Destination::PublicOnly,
            Some(ProviderNetwork::Local) | None => Destination::Any,
        }
    }

    pub fn upstream_model<'a>(&'a self, canonical: &'a str) -> &'a str {
        self.model_aliases
            .get(canonical)
            .map(String::as_str)
            .unwrap_or(canonical)
    }

    /// Header map safe for display: credential-looking values are redacted.
    pub fn display_headers(&self) -> BTreeMap<String, String> {
        self.headers
            .iter()
            .map(|(k, v)| {
                let lk = k.to_ascii_lowercase();
                let sensitive = ["auth", "key", "token", "secret", "cookie"]
                    .iter()
                    .any(|s| lk.contains(s));
                let shown = if sensitive {
                    crate::secret::REDACTED.to_string()
                } else {
                    v.clone()
                };
                (k.clone(), shown)
            })
            .collect()
    }
}

/// `anthropic-version` sent to Anthropic-dialect providers.
pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// Upstream headers for an API provider (completions and model lists
/// alike): dialect auth (when a key is given), then custom `headers`
/// replacing any same-named header case-insensitively, so there are never
/// duplicates and a provider may authenticate with a custom header and no
/// stored key at all.
pub fn api_auth_headers(
    p: &ApiProviderConfig,
    key: Option<&str>,
    beta: Option<&str>,
) -> Vec<(String, String)> {
    let mut h: Vec<(String, String)> = Vec::new();
    if let Some(k) = key {
        match p.dialect {
            ApiDialect::OpenaiChat | ApiDialect::OpenaiResponses => {
                h.push(("authorization".into(), format!("Bearer {k}")))
            }
            ApiDialect::AnthropicMessages => h.push(("x-api-key".into(), k.to_string())),
            ApiDialect::GeminiNative => h.push(("x-goog-api-key".into(), k.to_string())),
        }
    }
    if p.dialect == ApiDialect::AnthropicMessages {
        h.push(("anthropic-version".into(), ANTHROPIC_API_VERSION.into()));
        if let Some(b) = beta.filter(|b| !b.is_empty()) {
            h.push(("anthropic-beta".into(), b.to_string()));
        }
    }
    for (k, v) in &p.headers {
        h.retain(|(hk, _)| !hk.eq_ignore_ascii_case(k));
        h.push((k.clone(), v.clone()));
    }
    h
}

fn default_true() -> bool {
    true
}
fn default_weight() -> u32 {
    1
}
fn default_timeout() -> u64 {
    600
}
fn default_retry_statuses() -> Vec<u16> {
    vec![408, 429, 500, 502, 503, 504, 529]
}

/// A URL that gets account tokens or sign-in codes: `https://`, or `http://`
/// to a loopback host only (local mocks). Paths are appended to a `base`
/// URL, so it must have no query string or fragment.
fn validate_account_url(name: &str, raw: &str, base: bool) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|e| format!("{name} is not a valid URL: {e}"))?;
    let loopback = url.host().is_some_and(|h| is_loopback_host(&h));
    match url.scheme() {
        "https" if url.host().is_some() => {}
        "http" if loopback => {}
        "http" => {
            return Err(format!(
                "{name} must be https:// (http:// is only allowed for localhost, 127.0.0.1 or ::1)"
            ));
        }
        _ => return Err(format!("{name} must be https://")),
    }
    if base && (url.query().is_some() || url.fragment().is_some()) {
        return Err(format!("{name} must not have a query string or fragment"));
    }
    Ok(())
}

/// Why no sign-in code or refresh token would be sent to `raw`, the token
/// URL `name` (never repeating the URL).
pub fn token_url_problem(name: &str, raw: &str) -> Option<String> {
    account_url_problem(name, raw, false)
}

/// Why no account token would be sent to the URL `raw` called `name`.
fn account_url_problem(name: &str, raw: &str, base: bool) -> Option<String> {
    let checked = validate_account_url(name, raw, base).and_then(|()| {
        let checked = Destination::Account.check(raw);
        checked.map_err(|why| format!("{name}: {why}"))
    });
    checked.err()
}

const ANTHROPIC_BASE: &str = "pollers.anthropic_base_url";
const OPENAI_BASE: &str = "pollers.openai_base_url";
const GROK_BASE: &str = "pollers.grok_base_url";
const QUOTA_BASE: &str = "pollers.antigravity_quota_base_url";

impl PollerConfig {
    /// `anthropic_base_url` without a trailing slash, or why no account
    /// token may be sent there.
    pub fn anthropic_base(&self) -> CoreResult<&str> {
        validate_account_url(ANTHROPIC_BASE, &self.anthropic_base_url, true)
            .map_err(CoreError::Config)?;
        Ok(self.anthropic_base_url.trim().trim_end_matches('/'))
    }

    /// `antigravity_quota_base_url`, unless unset or blank.
    fn quota_base(&self) -> Option<&str> {
        self.antigravity_quota_base_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
    }

    /// As [`Self::anthropic_base`], of `openai_base_url`.
    pub fn openai_base(&self) -> CoreResult<&str> {
        validate_account_url(OPENAI_BASE, &self.openai_base_url, true)
            .map_err(CoreError::Config)?;
        Ok(self.openai_base_url.trim().trim_end_matches('/'))
    }

    /// As [`Self::anthropic_base`], of `grok_base_url`.
    pub fn grok_base(&self) -> CoreResult<&str> {
        validate_account_url(GROK_BASE, &self.grok_base_url, true).map_err(CoreError::Config)?;
        Ok(self.grok_base_url.trim().trim_end_matches('/'))
    }
}

/// Parse the `base_url` of API provider `id` for a save: an http(s) URL with
/// a host, without a user name or password, whose host is not a never-allowed
/// address (see [`crate::netguard`]). No name is looked up.
pub fn check_provider_url(id: &str, raw: &str) -> CoreResult<url::Url> {
    Destination::Any
        .check(raw)
        .map_err(|why| CoreError::Config(provider_url_problem(id, why)))
}

fn provider_url_problem(id: &str, why: Refusal) -> String {
    format!("api provider `{id}` base_url: {why}")
}

/// A stored URL that requests are refused to.
struct UrlProblem<'a> {
    field: String,
    value: &'a str,
    why: String,
}

/// Validate an id that is used as a filesystem path component (account homes)
/// or a stable key: `^[a-z0-9][a-z0-9_-]{0,63}$`. Lowercase-only so ids can
/// never collide on case-insensitive filesystems.
pub fn validate_resource_id(kind: &str, id: &str) -> CoreResult<()> {
    let b = id.as_bytes();
    let ok = !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-');
    if ok {
        Ok(())
    } else {
        Err(CoreError::Invalid(format!(
            "{kind} id `{id}` must match ^[a-z0-9][a-z0-9_-]{{0,63}}$"
        )))
    }
}

impl RouterConfig {
    /// URLs no request will be sent to. Not part of [`Self::validate`]: a
    /// stored one is warned about when the config is loaded and refused when
    /// it is used, but never keeps the router from starting.
    fn url_problems(&self) -> Vec<UrlProblem<'_>> {
        let mut out = Vec::new();
        for p in &self.api_providers {
            if let Err(why) = Destination::Any.check(&p.base_url) {
                out.push(UrlProblem {
                    field: format!("api provider `{}` base_url", p.id),
                    value: &p.base_url,
                    why: provider_url_problem(&p.id, why),
                });
            }
        }
        let pollers = &self.pollers;
        let mut account_urls = vec![
            (
                ANTHROPIC_BASE.to_string(),
                pollers.anthropic_base_url.as_str(),
                true,
            ),
            (
                OPENAI_BASE.to_string(),
                pollers.openai_base_url.as_str(),
                true,
            ),
            (GROK_BASE.to_string(), pollers.grok_base_url.as_str(), true),
        ];
        account_urls.extend(
            pollers
                .quota_base()
                .map(|u| (QUOTA_BASE.to_string(), u, true)),
        );
        for (provider, c) in self.signin.providers() {
            // Blank keeps the built-in one.
            if let Some(u) = c.token_url.as_deref().filter(|u| !u.trim().is_empty()) {
                account_urls.push((format!("signin.{provider}.token_url"), u, false));
            }
        }
        for (field, value, base) in account_urls {
            if let Some(why) = account_url_problem(&field, value, base) {
                out.push(UrlProblem { field, value, why });
            }
        }
        out
    }

    /// Name each stored URL that will be refused when it is used.
    fn warn_url_problems(&self) {
        for p in self.url_problems() {
            tracing::warn!(field = %p.field, "{}; requests to it are refused", p.why);
        }
    }

    /// Refuse a URL problem `before` did not have already.
    fn check_edited_urls(&self, before: &RouterConfig) -> CoreResult<()> {
        let known = before.url_problems();
        let new = self.url_problems().into_iter().find(|p| {
            !known
                .iter()
                .any(|k| k.field == p.field && k.value == p.value)
        });
        match new {
            Some(p) => Err(CoreError::Config(p.why)),
            None => Ok(()),
        }
    }

    /// Parse TOML or JSON (auto-detected by leading `{`). The error says where
    /// the mistake is, never what stands there: that can be a key.
    pub fn parse(text: &str) -> CoreResult<Self> {
        let mut cfg: RouterConfig = if text.trim_start().starts_with('{') {
            serde_json::from_str(text).map_err(|e| CoreError::Config(json_refusal(text, &e)))?
        } else {
            toml::from_str(text).map_err(|e| CoreError::Config(toml_refusal(text, &e)))?
        };
        // Files that name an input type twice loaded before `validate` refused
        // it, so they still do. A write that does is refused.
        for inputs in cfg
            .models
            .iter_mut()
            .filter_map(|m| m.input_modalities.as_mut())
        {
            let mut seen = BTreeSet::new();
            inputs.retain(|t| seen.insert(*t));
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> CoreResult<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text)
    }

    pub fn to_toml(&self) -> CoreResult<String> {
        toml::to_string_pretty(self).map_err(|e| CoreError::Config(e.to_string()))
    }

    pub fn account(&self, id: &str) -> Option<&AccountConfig> {
        self.accounts.iter().find(|a| a.id == id)
    }

    pub fn api_provider(&self, id: &str) -> Option<&ApiProviderConfig> {
        self.api_providers.iter().find(|p| p.id == id)
    }

    /// Resolve a requested model (canonical name or alias) to its route.
    pub fn route(&self, model: &str) -> Option<&ModelRoute> {
        self.models.iter().find(|m| m.model == model).or_else(|| {
            self.models
                .iter()
                .find(|m| m.aliases.iter().any(|a| a == model))
        })
    }

    /// Whether a route of another name has `model` as an alias, and so would
    /// serve it if the route named `model` were gone.
    pub fn another_routes_alias(&self, model: &str) -> bool {
        self.models
            .iter()
            .any(|m| m.model != model && m.aliases.iter().any(|a| a == model))
    }

    /// The `harness_model` of the first subscription tier of `model`'s route
    /// that serves `account` (explicit routes only; see
    /// [`crate::routing::ModelPoolRouter::harness_model_for`]).
    pub fn harness_model_for(&self, model: &str, account: &AccountConfig) -> Option<String> {
        self.route(model)?.harness_model_for(account)
    }

    /// Account and provider references of one route's (or wildcard's) tiers.
    fn validate_tiers(&self, what: &str, tiers: &[RouteTier]) -> CoreResult<()> {
        if tiers.is_empty() {
            return Err(CoreError::Config(format!("{what} has no tiers")));
        }
        for t in tiers {
            match &t.target {
                TierTarget::SubscriptionPool {
                    provider, accounts, ..
                } => {
                    for id in accounts {
                        let acct = self.account(id).ok_or_else(|| {
                            CoreError::Config(format!("{what} references unknown account `{id}`"))
                        })?;
                        if acct.provider != *provider {
                            return Err(CoreError::Config(format!(
                                "{what}: account `{id}` is not a {provider} account"
                            )));
                        }
                    }
                }
                TierTarget::ApiProviderPool { providers } => {
                    if providers.is_empty() {
                        return Err(CoreError::Config(format!(
                            "{what} has an empty api provider tier"
                        )));
                    }
                    for id in providers {
                        if self.api_provider(id).is_none() {
                            return Err(CoreError::Config(format!(
                                "{what} references unknown api provider `{id}`"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn validate_catalog(&self) -> CoreResult<()> {
        let c = &self.catalog;
        if c.poll_interval_secs == 0 {
            return Err(CoreError::Config(
                "catalog.poll_interval_secs must be > 0".into(),
            ));
        }
        if c.stale_ttl_secs == 0 {
            return Err(CoreError::Config(
                "catalog.stale_ttl_secs must be > 0".into(),
            ));
        }
        if c.removed_models.len() > MAX_REMOVED_MODELS {
            return Err(CoreError::Config(format!(
                "catalog.removed_models holds more than {MAX_REMOVED_MODELS} names"
            )));
        }
        for m in &c.removed_models {
            if m.trim() != m
                || m.is_empty()
                || m.chars().count() > MAX_REMOVED_MODEL_CHARS
                || m.chars().any(char::is_control)
            {
                return Err(CoreError::Config(format!(
                    "catalog.removed_models names must be 1-{MAX_REMOVED_MODEL_CHARS} characters with no control characters and no leading or trailing whitespace"
                )));
            }
        }
        for w in &c.wildcards {
            let p = &w.pattern;
            if p.is_empty() || !p.contains('*') || p.chars().any(char::is_whitespace) {
                return Err(CoreError::Config(format!(
                    "catalog wildcard `{p}` must be a non-empty pattern with a `*` and no whitespace"
                )));
            }
            if p.len() > crate::catalog::MAX_PATTERN_LEN {
                return Err(CoreError::Config(format!(
                    "catalog wildcard `{p}` is longer than {} bytes",
                    crate::catalog::MAX_PATTERN_LEN
                )));
            }
            self.validate_tiers(&format!("catalog wildcard `{p}`"), &w.tiers)?;
        }
        for p in &self.api_providers {
            for (field, globs) in [
                ("include", &p.discovery.include),
                ("exclude", &p.discovery.exclude),
            ] {
                for g in globs {
                    if g.is_empty() || g.trim() != g {
                        return Err(CoreError::Config(format!(
                            "api provider `{}` discovery.{field} globs must be non-empty with no leading or trailing whitespace",
                            p.id
                        )));
                    }
                    if g.len() > crate::catalog::MAX_PATTERN_LEN {
                        return Err(CoreError::Config(format!(
                            "api provider `{}` discovery.{field} glob is longer than {} bytes",
                            p.id,
                            crate::catalog::MAX_PATTERN_LEN
                        )));
                    }
                }
            }
            if let Some(path) = &p.discovery.models_path {
                validate_models_path(path).map_err(|why| {
                    CoreError::Config(format!(
                        "api provider `{}` discovery.models_path {why}",
                        p.id
                    ))
                })?;
            }
        }
        Ok(())
    }

    /// Validate the whole config, including the provider compliance invariant.
    pub fn validate(&self) -> CoreResult<()> {
        self.health.validate()?;
        self.estimates.validate()?;
        self.sound.validate()?;
        let swap_drain = self.server.swap_drain_timeout_secs;
        if !(1..=MAX_SWAP_DRAIN_TIMEOUT_SECS).contains(&swap_drain) {
            return Err(CoreError::Config(format!(
                "server.swap_drain_timeout_secs must be 1..={MAX_SWAP_DRAIN_TIMEOUT_SECS}, got {swap_drain}"
            )));
        }
        let mut account_ids = BTreeSet::new();
        for a in &self.accounts {
            validate_resource_id("account", &a.id).map_err(|e| CoreError::Config(e.to_string()))?;
            if !account_ids.insert(a.id.as_str()) {
                return Err(CoreError::Config(format!(
                    "duplicate account id `{}`",
                    a.id
                )));
            }
            a.provider.check_http_oauth(a.http_oauth_enabled)?;
            if a.weight == 0 {
                return Err(CoreError::Config(format!(
                    "account `{}` weight must be > 0",
                    a.id
                )));
            }
        }
        let mut provider_ids = BTreeSet::new();
        for p in &self.api_providers {
            validate_resource_id("api provider", &p.id)
                .map_err(|e| CoreError::Config(e.to_string()))?;
            if !provider_ids.insert(p.id.as_str()) {
                return Err(CoreError::Config(format!(
                    "duplicate api provider id `{}`",
                    p.id
                )));
            }
            if !(p.base_url.starts_with("http://") || p.base_url.starts_with("https://")) {
                return Err(CoreError::Config(format!(
                    "api provider `{}` base_url must be http(s)",
                    p.id
                )));
            }
            for cap in [p.daily_cap_usd, p.monthly_cap_usd].into_iter().flatten() {
                if !cap.is_finite() || cap < 0.0 {
                    return Err(CoreError::Config(format!(
                        "api provider `{}` spend caps must be >= 0",
                        p.id
                    )));
                }
            }
            // A NaN, infinite or negative price makes recorded spend wrong, so
            // the spend caps would not hold. `0` is a free or unpriced provider.
            for (field, price) in [
                ("input_per_mtok", p.pricing.input_per_mtok),
                ("output_per_mtok", p.pricing.output_per_mtok),
                ("cache_read_per_mtok", p.pricing.cache_read_per_mtok),
                ("cache_write_per_mtok", p.pricing.cache_write_per_mtok),
                ("per_image", p.pricing.per_image),
            ] {
                if !price.is_finite() || price < 0.0 {
                    return Err(CoreError::Config(format!(
                        "api provider `{}` pricing.{field} must be a finite number >= 0",
                        p.id
                    )));
                }
            }
            if p.weight == 0 {
                return Err(CoreError::Config(format!(
                    "api provider `{}` weight must be > 0",
                    p.id
                )));
            }
        }
        for (name, ua) in [
            (
                "pollers.anthropic_user_agent",
                &self.pollers.anthropic_user_agent,
            ),
            (
                "pollers.antigravity_user_agent",
                &self.pollers.antigravity_user_agent,
            ),
        ] {
            // Sent as an HTTP header value: printable ASCII only, so it can
            // never fail `HeaderValue::from_str` (or split a header) at runtime.
            if ua
                .as_deref()
                .is_some_and(|ua| ua.bytes().any(|b| b < 0x20 || b == 0x7f || !b.is_ascii()))
            {
                return Err(CoreError::Config(format!(
                    "{name} must be printable ASCII (no control or non-ASCII characters)"
                )));
            }
        }
        // Sent in a query string and a header: a short version made only of
        // characters that need no escaping in either.
        if let Some(v) = self
            .pollers
            .codex_client_version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let ok = v.len() <= MAX_CODEX_CLIENT_VERSION_LEN
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
            if !ok {
                return Err(CoreError::Config(format!(
                    "pollers.codex_client_version must be 1-{MAX_CODEX_CLIENT_VERSION_LEN} characters of A-Z, a-z, 0-9, `.`, `_`, `+` or `-`"
                )));
            }
        }
        if let Some(url) = self.pollers.quota_base() {
            validate_account_url(QUOTA_BASE, url, true).map_err(CoreError::Config)?;
        }
        if self.server.max_body_bytes < 1024 {
            return Err(CoreError::Config(
                "server.max_body_bytes must be at least 1024".into(),
            ));
        }
        let mut model_names = BTreeSet::new();
        for m in &self.models {
            if !model_names.insert(m.model.as_str()) {
                return Err(CoreError::Config(format!(
                    "duplicate model route `{}`",
                    m.model
                )));
            }
            self.validate_tiers(&format!("model `{}`", m.model), &m.tiers)?;
            validate_route_details(m)?;
            validate_route_efforts(m)?;
            validate_route_speeds(m)?;
        }
        self.validate_catalog()?;
        for p in &self.api_providers {
            validate_modality_globs(
                &format!("api provider `{}` input_modalities", p.id),
                &p.input_modalities,
            )?;
        }
        for (provider, s) in &self.subscriptions {
            validate_modality_globs(
                &format!("subscriptions.{provider}.input_modalities"),
                &s.input_modalities,
            )?;
            validate_modality_globs(
                &format!("subscriptions.{provider}.acp_input_modalities"),
                &s.acp_input_modalities,
            )?;
        }
        Ok(())
    }
}

/// The model-glob keys of an `input_modalities` table: non-empty, no
/// leading or trailing whitespace, at most [`crate::catalog::MAX_PATTERN_LEN`]
/// bytes. The modality names themselves are checked when parsed.
fn validate_modality_globs(what: &str, map: &crate::modality::ModalityOverrides) -> CoreResult<()> {
    for g in map.keys() {
        if g.is_empty() || g.trim() != g {
            return Err(CoreError::Config(format!(
                "{what} keys must be non-empty model globs with no leading or trailing whitespace"
            )));
        }
        if g.len() > crate::catalog::MAX_PATTERN_LEN {
            return Err(CoreError::Config(format!(
                "{what} glob is longer than {} bytes",
                crate::catalog::MAX_PATTERN_LEN
            )));
        }
    }
    Ok(())
}

/// A route's `display_name`, `context_window` and `input_modalities` (no
/// duplicates).
fn validate_route_details(m: &ModelRoute) -> CoreResult<()> {
    if let Some(n) = &m.display_name
        && (n.is_empty()
            || n.trim() != n
            || n.chars().count() > MAX_ROUTE_DISPLAY_NAME_CHARS
            || n.chars().any(char::is_control))
    {
        return Err(CoreError::Config(format!(
            "model `{}` display_name must be 1-{MAX_ROUTE_DISPLAY_NAME_CHARS} characters with no control characters and no leading or trailing whitespace",
            m.model
        )));
    }
    if let Some(w) = m.context_window
        && !(1..=MAX_CONTEXT_WINDOW).contains(&w)
    {
        return Err(CoreError::Config(format!(
            "model `{}` context_window must be 1..={MAX_CONTEXT_WINDOW} tokens, got {w}",
            m.model
        )));
    }
    let inputs = m.input_modalities.as_deref().unwrap_or_default();
    for (i, t) in inputs.iter().enumerate() {
        if inputs[..i].contains(t) {
            return Err(CoreError::Config(format!(
                "model `{}` lists input type `{}` twice",
                m.model,
                t.as_str()
            )));
        }
    }
    Ok(())
}

/// A route's explicit `efforts` / `default_effort`: each a 1-32 byte
/// `[a-z0-9_-]` name, no duplicates, and a default that is one of `efforts`
/// when both are set.
fn validate_route_efforts(m: &ModelRoute) -> CoreResult<()> {
    let mut seen = BTreeSet::new();
    for e in &m.efforts {
        if !crate::catalog::effort_token_ok(e) {
            return Err(CoreError::Config(format!(
                "model `{}` effort `{e}` must be 1-{} characters of a-z, 0-9, `_` or `-`",
                m.model,
                crate::catalog::MAX_EFFORT_LEN
            )));
        }
        if !seen.insert(e.as_str()) {
            return Err(CoreError::Config(format!(
                "model `{}` lists effort `{e}` twice",
                m.model
            )));
        }
    }
    if let Some(d) = &m.default_effort {
        if !crate::catalog::effort_token_ok(d) {
            return Err(CoreError::Config(format!(
                "model `{}` default_effort `{d}` must be 1-{} characters of a-z, 0-9, `_` or `-`",
                m.model,
                crate::catalog::MAX_EFFORT_LEN
            )));
        }
        if !m.efforts.is_empty() && !m.efforts.contains(d) {
            return Err(CoreError::Config(format!(
                "model `{}` default_effort `{d}` is not one of its efforts",
                m.model
            )));
        }
    }
    Ok(())
}

/// A route's explicit `speeds` / `default_speed`: each one of
/// [`CANONICAL_SPEEDS`](crate::catalog::CANONICAL_SPEEDS), no duplicates,
/// and a default that is one of `speeds` when both are set.
fn validate_route_speeds(m: &ModelRoute) -> CoreResult<()> {
    let canonical = |s: &str| crate::catalog::CANONICAL_SPEEDS.contains(&s);
    let names = crate::catalog::CANONICAL_SPEEDS.join(", ");
    let mut seen = BTreeSet::new();
    for s in &m.speeds {
        if !canonical(s) {
            return Err(CoreError::Config(format!(
                "model `{}` speed `{s}` must be one of {names}",
                m.model
            )));
        }
        if !seen.insert(s.as_str()) {
            return Err(CoreError::Config(format!(
                "model `{}` lists speed `{s}` twice",
                m.model
            )));
        }
    }
    if let Some(d) = &m.default_speed {
        if !canonical(d) {
            return Err(CoreError::Config(format!(
                "model `{}` default_speed `{d}` must be one of {names}",
                m.model
            )));
        }
        if !m.speeds.is_empty() && !m.speeds.contains(d) {
            return Err(CoreError::Config(format!(
                "model `{}` default_speed `{d}` is not one of its speeds",
                m.model
            )));
        }
    }
    Ok(())
}

/// Holds the live configuration and publishes atomic updates.
///
/// Its file can change under it, by hand or by the other process of a hot
/// swap, so every write starts from the file as it is then, and
/// [`Self::refresh`] follows it in between.
#[derive(Clone)]
pub struct ConfigStore {
    tx: Arc<watch::Sender<Arc<RouterConfig>>>,
    path: Option<PathBuf>,
    file: Arc<parking_lot::Mutex<FileState>>,
    handed_over: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
}

/// What a [`ConfigStore`] knows of its file. Every read and write of the file
/// happens under its lock.
#[derive(Default)]
struct FileState {
    /// SHA-256 of the text last read or written (which may hold secrets).
    seen: Option<[u8; 32]>,
    /// That text has a setting this version does not know.
    unknown: bool,
}

/// Why a process that handed over changes no settings it cannot know.
const HANDED_OVER: &str = "the router was just updated and nothing was changed; try again";

impl ConfigStore {
    pub fn new(config: RouterConfig, path: Option<PathBuf>) -> CoreResult<Self> {
        config.validate()?;
        config.warn_url_problems();
        let (tx, _rx) = watch::channel(Arc::new(config));
        Ok(Self {
            tx: Arc::new(tx),
            path,
            file: Arc::default(),
            handed_over: Arc::default(),
            revision: Arc::default(),
        })
    }

    pub fn load(path: &Path) -> CoreResult<Self> {
        let text = std::fs::read_to_string(path)?;
        let store = Self::new(RouterConfig::parse(&text)?, Some(path.to_path_buf()))?;
        store.file.lock().saw(&text);
        Ok(store)
    }

    /// Snapshot of the current configuration. Hold it for the life of a request.
    pub fn current(&self) -> Arc<RouterConfig> {
        self.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<RouterConfig>> {
        self.tx.subscribe()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Number of configurations published since this store was created.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Whether a hot swap made another process the router: this one only
    /// finishes what it has, and the file is the other one's.
    pub fn handed_over(&self) -> bool {
        self.handed_over.load(Ordering::SeqCst)
    }

    /// Set when a hot swap commits, cleared when it is taken back. Waits for
    /// a write in progress.
    pub fn set_handed_over(&self, handed_over: bool) {
        let _file = self.file.lock();
        self.handed_over.store(handed_over, Ordering::SeqCst);
    }

    /// In a process that handed over, take up what the other one changed.
    /// Fails when this one cannot know the rules in the file: it does not
    /// load here, or has a setting this version does not know. One that was
    /// there from the start counts too, a typo included: what it means may
    /// have changed since, and a save here would drop it. In any other process
    /// the live config counts, and this does nothing.
    pub fn follow_after_handover(&self) -> CoreResult<()> {
        if !self.handed_over() {
            return Ok(());
        }
        self.follow_locked(&mut self.file.lock())
    }

    fn follow_locked(&self, file: &mut FileState) -> CoreResult<()> {
        if self.refresh_locked(file).is_err() || file.unknown {
            return Err(CoreError::Conflict(HANDED_OVER.into()));
        }
        Ok(())
    }

    fn publish_locked(&self, config: Arc<RouterConfig>) {
        self.tx.send_replace(config);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    /// Validate and publish a full replacement (in-memory only).
    pub fn replace(&self, config: RouterConfig) -> CoreResult<()> {
        let _file = self.file.lock();
        config.validate()?;
        config.warn_url_problems();
        self.publish_locked(Arc::new(config));
        Ok(())
    }

    /// Clone-modify-validate-persist-publish, on top of what the file says by
    /// now. Rejected edits (or a failed write) leave the file untouched, and
    /// the live config as the file has it.
    ///
    /// A changed file that does not load is written over, but never by a
    /// process that handed over ([`Self::follow_after_handover`]).
    ///
    /// The lock holds within one process. If both processes of a hot swap
    /// write within the same few milliseconds, the later one wins: accepted,
    /// rather than a lock file that a killed process could leave behind.
    pub fn update<F>(&self, f: F) -> CoreResult<Arc<RouterConfig>>
    where
        F: FnOnce(&mut RouterConfig) -> CoreResult<()>,
    {
        let mut file = self.file.lock();
        if self.handed_over() {
            self.follow_locked(&mut file)?;
        } else if self.refresh_locked(&mut file).is_err() {
            tracing::warn!("the changed config file cannot be loaded; saving over it");
        }
        let current = self.current();
        let mut next = (*current).clone();
        f(&mut next)?;
        next.validate()?;
        next.check_edited_urls(&current)?;
        let next = Arc::new(next);
        self.persist_locked(&mut file, &next)?;
        self.publish_locked(next.clone());
        Ok(next)
    }

    /// Re-read the backing file (if any) and publish it. Serialized with
    /// `update` so a reload can never interleave with a write.
    pub fn reload(&self) -> CoreResult<Arc<RouterConfig>> {
        let mut file = self.file.lock();
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| CoreError::Config("config store has no backing file".into()))?;
        let text = std::fs::read_to_string(path).map_err(CoreError::from);
        self.load_locked(&mut file, text)
    }

    /// Publish the file if its content is not what this store last read or
    /// wrote. Whether it was.
    pub fn refresh(&self) -> CoreResult<bool> {
        self.refresh_locked(&mut self.file.lock())
    }

    fn refresh_locked(&self, file: &mut FileState) -> CoreResult<bool> {
        let Some(path) = &self.path else {
            return Ok(false);
        };
        let text = match std::fs::read_to_string(path) {
            // Not written yet.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && file.seen.is_none() => {
                return Ok(false);
            }
            Ok(text) if file.seen == Some(digest(&text)) => return Ok(false),
            text => text.map_err(CoreError::from),
        };
        self.load_locked(file, text).map(|_| true)
    }

    fn load_locked(
        &self,
        file: &mut FileState,
        text: CoreResult<String>,
    ) -> CoreResult<Arc<RouterConfig>> {
        let text = text?;
        let cfg = Arc::new(RouterConfig::parse(&text)?);
        cfg.warn_url_problems();
        // Also with a setting this version does not know, for `/v1` after a
        // handover: to go by the old config instead would miss every rule
        // tightened in the part it does know.
        self.publish_locked(cfg.clone());
        // Last: a panic before it leaves the file to be read again, and never
        // counts an edit as seen that is not live, which the next save would
        // undo.
        file.saw(&text);
        Ok(cfg)
    }

    fn persist_locked(&self, file: &mut FileState, cfg: &RouterConfig) -> CoreResult<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let json = path.extension().and_then(|e| e.to_str()) == Some("json");
        let text = render_config_file(cfg, json)?;
        crate::layout::write_private_file(path, text.as_bytes())?;
        file.saw(&text);
        Ok(())
    }
}

impl FileState {
    /// `text`, which loads, is what the file holds.
    fn saw(&mut self, text: &str) {
        self.unknown = has_unknown_setting(text);
        self.seen = Some(digest(text));
    }
}

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text).into()
}

/// Whether `text` has a setting that this version ignores. One inside a route
/// tier's `target` is not found: serde reads such a table as a whole.
fn has_unknown_setting(text: &str) -> bool {
    let mut unknown = false;
    let mut note = |_: serde_ignored::Path<'_>| unknown = true;
    // `text` was loaded already: an error has nothing to add.
    if text.trim_start().starts_with('{') {
        let mut json = serde_json::Deserializer::from_str(text);
        let _ = serde_ignored::deserialize::<_, _, RouterConfig>(&mut json, &mut note);
    } else {
        let toml = toml::Deserializer::new(text);
        let _ = serde_ignored::deserialize::<_, _, RouterConfig>(toml, &mut note);
    }
    unknown
}

/// Settings whose entries are named in the file, not by this version.
const NAMED_IN_THE_FILE: [&str; 10] = [
    "acp_input_modalities",
    "domains",
    "headers",
    "input_modalities",
    "model_aliases",
    "per_grant",
    "probe_models",
    "profiles",
    "response_format",
    "tiers",
];

/// Why the JSON `text` does not load, repeating nothing from it.
fn json_refusal(text: &str, e: &serde_json::Error) -> String {
    let (line, column) = (e.line(), e.column());
    let shown = e.to_string();
    let message = shown
        .strip_suffix(&format!(" at line {line} column {column}"))
        .unwrap_or(&shown);
    // A wrong type where an enum belongs is a syntax error to the parser, too.
    if !e.is_data() && serde_json::from_str::<serde_json::Value>(text).is_err() {
        // The parser's own words: these quote nothing.
        return format!("line {line}, column {column}: not valid JSON: {message}");
    }
    let mut json = serde_json::Deserializer::from_str(text);
    let refused = serde_path_to_error::deserialize::<_, RouterConfig>(&mut json);
    let path = refused.err().map(|e| e.path().clone());
    format!(
        "line {line}, column {column}: {}",
        setting_refusal(path, message)
    )
}

/// Why the TOML `text` does not load, repeating nothing from it.
fn toml_refusal(text: &str, e: &toml::de::Error) -> String {
    let before = e.span().and_then(|s| text.get(..s.start));
    let place = before.map_or_else(String::new, |before| {
        let line = before.matches('\n').count() + 1;
        let column = before.chars().rev().take_while(|c| *c != '\n').count() + 1;
        format!("line {line}, column {column}: ")
    });
    if text.parse::<toml::Table>().is_err() {
        return format!("{place}not valid TOML, or a name that is there twice");
    }
    let toml = toml::Deserializer::new(text);
    let refused = serde_path_to_error::deserialize::<_, RouterConfig>(toml);
    let path = refused.err().map(|e| e.path().clone());
    format!("{place}{}", setting_refusal(path, e.message()))
}

/// The setting at `path` and what it should be, out of serde's `message`.
/// That quotes the refused value or name first; what it expected instead, last
/// in it, is always this version's own wording.
fn setting_refusal(path: Option<serde_path_to_error::Path>, message: &str) -> String {
    use serde_path_to_error::Segment;
    let starts = |with: &[&str]| with.iter().any(|w| message.starts_with(w));
    let unknown = starts(&["unknown field `"]);
    let quotes = starts(&[
        "invalid type: ",
        "invalid value: ",
        "invalid length ",
        "unknown variant `",
    ]);
    let expected = message.rsplit_once(", expected ").map(|(_, e)| e);
    let why = match expected {
        Some(e) if unknown => format!("unknown setting, expected {e}"),
        Some(e) if quotes => format!("expected {e}"),
        // These name a setting this version knows.
        _ if starts(&["missing field `", "duplicate field `"]) => message.to_string(),
        _ => "this value is not accepted".to_string(),
    };

    let mut segments: Vec<&Segment> = path.iter().flat_map(|p| p.iter()).collect();
    if unknown {
        // The unknown name itself.
        segments.pop();
    }
    let mut at = String::new();
    let mut named_in_the_file = false;
    for segment in segments {
        match segment {
            Segment::Seq { index } => {
                at.push_str(&format!("[{index}]"));
                named_in_the_file = false;
            }
            Segment::Map { key } => {
                if !at.is_empty() {
                    at.push('.');
                }
                // The second check is for a setting that list misses.
                let ours =
                    !named_in_the_file && key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                at.push_str(if ours { key } else { "*" });
                named_in_the_file = !named_in_the_file && NAMED_IN_THE_FILE.contains(&key.as_str());
            }
            // A provider's name in a table by provider.
            Segment::Unknown => at.push_str(".*"),
            Segment::Enum { .. } => {}
        }
    }
    if at.is_empty() {
        why
    } else {
        format!("{at}: {why}")
    }
}

/// Render the config for its own (0600) file. `SecretString` serializes as a
/// redaction marker everywhere, so `[signin.<provider>] client_secret` values
/// are written back explicitly here; no other output path ever carries them.
fn render_config_file(cfg: &RouterConfig, json: bool) -> CoreResult<String> {
    let secrets = cfg.signin.client_secrets();
    if secrets.is_empty() {
        return if json {
            Ok(serde_json::to_string_pretty(cfg)?)
        } else {
            cfg.to_toml()
        };
    }
    let mut v = serde_json::to_value(cfg)?;
    for (provider, secret) in secrets {
        if let Some(p) = v
            .get_mut("signin")
            .and_then(|s| s.get_mut(provider))
            .and_then(serde_json::Value::as_object_mut)
        {
            p.insert(
                "client_secret".into(),
                serde_json::Value::String(secret.expose().to_string()),
            );
        }
    }
    if json {
        return Ok(serde_json::to_string_pretty(&v)?);
    }
    strip_nulls(&mut v);
    toml::to_string_pretty(&v).map_err(|e| CoreError::Config(e.to_string()))
}

/// TOML has no null: drop `null` object members (unset options) recursively.
fn strip_nulls(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::Object(m) => {
            m.retain(|_, x| !x.is_null());
            m.values_mut().for_each(strip_nulls);
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(strip_nulls),
        _ => {}
    }
}

/// `discovery.models_path` is joined onto the provider's `base_url`, and the
/// provider's key goes with the request, so it must stay a plain relative
/// path on that host: no scheme, no `//` authority, no `..`, no query or
/// fragment, no `@` or `%`, no whitespace or control bytes. One leading `/`
/// is allowed.
fn validate_models_path(path: &str) -> Result<(), &'static str> {
    if path.is_empty() {
        return Err("must not be empty");
    }
    if path.trim() != path {
        return Err("must have no leading or trailing whitespace");
    }
    if path.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("must not contain whitespace or control characters");
    }
    if path.contains("://") || path.starts_with("//") {
        return Err("must be a path on the provider's host, not a URL");
    }
    if path.contains('\\') {
        return Err("must not contain `\\`");
    }
    if path.contains("..") {
        return Err("must not contain `..`");
    }
    if path.contains('?') || path.contains('#') {
        return Err("must not contain `?` or `#`");
    }
    // `@` can turn the path into userinfo (`@evil.example/models` moves the
    // host if joined as text) and `%` hides `..` or `/` as escapes.
    if path.contains('@') || path.contains('%') {
        return Err("must not contain `@` or `%`");
    }
    if path.len() > 256 {
        return Err("is longer than 256 bytes");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::{RouteTier, RoutingStrategy};

    #[test]
    fn swap_drain_defaults_to_two_minutes_and_is_bounded() {
        let c = RouterConfig::parse("").unwrap();
        assert_eq!(c.server.swap_drain_timeout_secs, 120);
        // The stop drain is unchanged.
        assert_eq!(c.server.drain_timeout_secs, 30);
        let with =
            |v: &str| RouterConfig::parse(&format!("[server]\nswap_drain_timeout_secs = {v}\n"));
        assert_eq!(with("1").unwrap().server.swap_drain_timeout_secs, 1);
        assert_eq!(with("3600").unwrap().server.swap_drain_timeout_secs, 3600);
        for bad in ["0", "3601"] {
            let err = with(bad).unwrap_err().to_string();
            assert!(
                err.contains("server.swap_drain_timeout_secs must be 1..=3600"),
                "{bad}: {err}"
            );
        }
    }

    #[test]
    fn sound_is_off_by_default_and_bounded() {
        let c = RouterConfig::parse("").unwrap();
        assert!(!c.sound.enabled && c.sound.is_default());
        assert_eq!(
            (c.sound.reply_wait_secs, c.sound.render_timeout_secs),
            (50, 960)
        );
        let on = RouterConfig::parse("[sound]\nenabled = true\n").unwrap();
        assert!(on.sound.enabled);
        for bad in [
            "reply_wait_secs = 0",
            "render_timeout_secs = 3601",
            "max_concurrent_renders = 0",
            "max_tasks = 10001",
            "task_ttl_secs = 0",
            "typo = 1",
        ] {
            assert!(
                RouterConfig::parse(&format!("[sound]\n{bad}\n")).is_err(),
                "{bad}"
            );
        }
    }

    fn sample() -> RouterConfig {
        RouterConfig::parse(
            r#"
            [[accounts]]
            id = "cc-1"
            provider = "claude_code"
            plan_tier = "max_20x"

            [[accounts]]
            id = "ag-1"
            provider = "antigravity"

            [[api_providers]]
            id = "api-a"
            dialect = "anthropic_messages"
            base_url = "https://example.invalid"
            api_keys = ["sk-test-123"]

            [[models]]
            model = "claude-opus-5-5"
            [[models.tiers]]
            target = { kind = "subscription_pool", provider = "claude_code", accounts = ["cc-1"] }
            [[models.tiers]]
            strategy = "lowest_cost"
            target = { kind = "api_provider_pool", providers = ["api-a"] }
            "#,
        )
        .unwrap()
    }

    #[test]
    fn parses_toml_and_routes() {
        let cfg = sample();
        assert!(cfg.reset_policy.auto_consume_enabled);
        let r = cfg.route("claude-opus-5-5").unwrap();
        assert_eq!(r.tiers.len(), 2);
        assert_eq!(r.tiers[1].strategy, RoutingStrategy::LowestCost);
        // secrets never serialize back out
        let out = cfg.to_toml().unwrap();
        assert!(!out.contains("sk-test-123"));
    }

    #[test]
    fn rejects_http_oauth_on_acp_only_providers() {
        for p in ["antigravity", "muse"] {
            let text = format!(
                "[[accounts]]\nid = \"x\"\nprovider = \"{p}\"\nhttp_oauth_enabled = true\n"
            );
            let err = RouterConfig::parse(&text).unwrap_err();
            assert!(matches!(err, CoreError::Compliance(_)), "{p}: {err}");
        }
        for p in ["claude_code", "codex", "grok"] {
            let text = format!(
                "[[accounts]]\nid = \"x\"\nprovider = \"{p}\"\nhttp_oauth_enabled = true\n"
            );
            assert!(RouterConfig::parse(&text).is_ok(), "{p}");
        }
    }

    #[test]
    fn store_update_rejects_compliance_violation_and_keeps_old() {
        let store = ConfigStore::new(sample(), None).unwrap();
        let err = store
            .update(|c| {
                c.accounts[1].http_oauth_enabled = true;
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(err, CoreError::Compliance(_)));
        assert!(!store.current().accounts[1].http_oauth_enabled);
    }

    #[test]
    fn hot_reload_does_not_mutate_in_flight_snapshot() {
        let store = ConfigStore::new(sample(), None).unwrap();
        let mut rx = store.subscribe();
        let in_flight = store.current();
        store
            .update(|c| {
                c.models[0].tiers.push(RouteTier {
                    name: None,
                    strategy: RoutingStrategy::StrictPriority,
                    target: TierTarget::ApiProviderPool {
                        providers: vec!["api-a".into()],
                    },
                });
                Ok(())
            })
            .unwrap();
        assert_eq!(in_flight.models[0].tiers.len(), 2);
        assert_eq!(store.current().models[0].tiers.len(), 3);
        assert!(rx.has_changed().unwrap());
        assert_eq!(rx.borrow_and_update().models[0].tiers.len(), 3);
    }

    #[test]
    fn rejects_anthropic_user_agent_that_is_not_a_header_value() {
        for bad in [
            "claude-cli/1.0\r\nx-evil: 1",
            "claude-cli/1.0\n",
            "ua\u{7f}",
            "ua-é",
            "a\tb",
        ] {
            let mut cfg = sample();
            cfg.pollers.anthropic_user_agent = Some(bad.into());
            assert!(cfg.validate().is_err(), "{bad:?} accepted");
        }
        for ok in ["claude-cli/9.9.9 (external, cli)", "  "] {
            let mut cfg = sample();
            cfg.pollers.anthropic_user_agent = Some(ok.into());
            assert!(cfg.validate().is_ok(), "{ok:?} rejected");
        }
        let store = ConfigStore::new(sample(), None).unwrap();
        assert!(
            store
                .update(|c| {
                    c.pollers.anthropic_user_agent = Some("x\r\ny".into());
                    Ok(())
                })
                .is_err()
        );
        assert!(store.current().pollers.anthropic_user_agent.is_none());
    }

    #[test]
    fn validates_codex_client_version() {
        let too_long = "9".repeat(MAX_CODEX_CLIENT_VERSION_LEN + 1);
        let longest = "9".repeat(MAX_CODEX_CLIENT_VERSION_LEN);
        for bad in [
            "0.176.0\r\nx-evil: 1",
            "0.176.0&limit=1",
            "0.176 .0",
            "0.176/0",
            "v\u{e9}",
            too_long.as_str(),
        ] {
            let mut cfg = sample();
            cfg.pollers.codex_client_version = Some(bad.into());
            assert!(cfg.validate().is_err(), "{bad:?} accepted");
        }
        for ok in [
            "0.176.0",
            " 0.177.0-alpha.1+build_7 ",
            "   ",
            "",
            longest.as_str(),
        ] {
            let mut cfg = sample();
            cfg.pollers.codex_client_version = Some(ok.into());
            assert!(cfg.validate().is_ok(), "{ok:?} rejected");
        }
        let cfg = RouterConfig::parse("[pollers]\ncodex_client_version = \"0.180.0\"\n").unwrap();
        assert_eq!(cfg.pollers.codex_client_version.as_deref(), Some("0.180.0"));
        assert!(RouterConfig::parse("[pollers]\ncodex_client_version = \"0.1?x\"\n").is_err());
        assert_eq!(PollerConfig::default().codex_client_version, None);
    }

    /// A config whose URLs no request will be sent to.
    const BAD_URLS: &str = r#"
        [pollers]
        anthropic_base_url = "http://usage.example.test"
        openai_base_url = "https://169.254.169.254"
        grok_base_url = "http://plan.example.test"
        [signin.codex]
        token_url = "http://192.168.1.10/token"
        [[api_providers]]
        id = "userinfo"
        dialect = "openai_chat"
        base_url = "https://user:pass@api.example.test/v1"
        [[api_providers]]
        id = "literal"
        dialect = "openai_chat"
        base_url = "http://[::ffff:169.254.169.254]/v1"
    "#;

    #[test]
    fn stored_bad_urls_load_and_only_an_edit_of_them_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, BAD_URLS).unwrap();
        let store = ConfigStore::load(&path).unwrap();
        let fields = |c: &RouterConfig| -> Vec<String> {
            c.url_problems().into_iter().map(|p| p.field).collect()
        };
        assert_eq!(
            fields(&store.current()),
            [
                "api provider `userinfo` base_url",
                "api provider `literal` base_url",
                "pollers.anthropic_base_url",
                "pollers.openai_base_url",
                "pollers.grok_base_url",
                "signin.codex.token_url",
            ]
        );
        // No reason repeats a URL, which may hold a password.
        for p in store.current().url_problems() {
            assert!(p.why.starts_with(&p.field), "{}", p.why);
            assert!(
                !p.why.contains("pass@") && !p.why.contains("169.254"),
                "{}",
                p.why
            );
        }
        // Account tokens go nowhere meanwhile.
        assert!(store.current().pollers.anthropic_base().is_err());
        assert!(store.current().pollers.grok_base().is_err());

        // Any other edit still works, before and after a reload.
        for weight in [2, 3] {
            store
                .update(|c| {
                    c.api_providers[0].weight = weight;
                    Ok(())
                })
                .unwrap();
            store.reload().unwrap();
        }
        // Another bad value, in place of a bad one or a good one, is refused.
        type Edit = fn(&mut RouterConfig);
        let edits: [(&str, Edit); 7] = [
            ("api provider `literal` base_url", |c| {
                c.api_providers[1].base_url = "http://169.254.169.254/v1".into();
            }),
            ("api provider `userinfo` base_url", |c| {
                c.api_providers[0].base_url = "https://".into();
            }),
            ("pollers.anthropic_base_url", |c| {
                c.pollers.anthropic_base_url = "https://usage.example.test/?a=b".into();
            }),
            ("pollers.openai_base_url", |c| {
                c.pollers.openai_base_url = "http://192.168.1.10".into();
            }),
            ("pollers.grok_base_url", |c| {
                c.pollers.grok_base_url = "https://plan.example.test/#x".into();
            }),
            ("pollers.antigravity_quota_base_url", |c| {
                c.pollers.antigravity_quota_base_url = Some("https://[fe80::1]".into());
            }),
            ("signin.codex.token_url", |c| {
                c.signin.codex.as_mut().unwrap().token_url = Some("ftp://h.example/t".into());
            }),
        ];
        for (field, edit) in edits {
            let before = std::fs::read(&path).unwrap();
            let err = store
                .update(|c| {
                    edit(c);
                    Ok(())
                })
                .unwrap_err()
                .to_string();
            assert!(err.contains(field), "{field}: {err}");
            assert_eq!(std::fs::read(&path).unwrap(), before, "{field}");
        }
        // Good ones are taken.
        store
            .update(|c| {
                c.pollers.anthropic_base_url = "http://127.0.0.1:9".into();
                c.pollers.openai_base_url = "https://192.168.1.10/".into();
                c.pollers.grok_base_url = "http://localhost:9/".into();
                c.signin.codex.as_mut().unwrap().token_url =
                    Some("https://sso.example.test/token?tenant=1".into());
                c.api_providers[0].base_url = "http://192.168.1.10:8000/v1".into();
                c.api_providers[1].base_url = "http://100.64.0.1/v1".into();
                Ok(())
            })
            .unwrap();
        let cfg = store.current();
        assert!(cfg.url_problems().is_empty());
        assert_eq!(cfg.pollers.openai_base().unwrap(), "https://192.168.1.10");
        assert_eq!(cfg.pollers.grok_base().unwrap(), "http://localhost:9");
    }

    #[test]
    fn a_provider_network_mark_is_optional_and_never_stops_a_load() {
        let load = |line: &str| {
            RouterConfig::parse(&format!(
                "[[api_providers]]\nid = \"p\"\ndialect = \"openai_chat\"\n\
                 base_url = \"https://api.example.test/v1\"\n{line}\n"
            ))
            .unwrap()
        };
        for (line, mark, to) in [
            ("", None, Destination::Any),
            (
                "network = \"local\"",
                Some(ProviderNetwork::Local),
                Destination::Any,
            ),
            (
                "network = \"public\"",
                Some(ProviderNetwork::Public),
                Destination::PublicOnly,
            ),
            // Not a mark this version knows: the stricter one.
            (
                "network = \"else\"",
                Some(ProviderNetwork::Public),
                Destination::PublicOnly,
            ),
            (
                "network = 1",
                Some(ProviderNetwork::Public),
                Destination::PublicOnly,
            ),
            // Fields a version does not know are ignored, so an older one
            // loads a config with the mark.
            ("not_a_field = true", None, Destination::Any),
        ] {
            let cfg = load(line);
            let p = &cfg.api_providers[0];
            assert_eq!((p.network, p.destination()), (mark, to), "{line}");
            let text = cfg.to_toml().unwrap();
            assert_eq!(text.contains("network"), mark.is_some(), "{text}");
            let again = RouterConfig::parse(&text).unwrap();
            assert_eq!(again.api_providers[0].network, mark, "{line}");
        }
    }

    #[test]
    fn validates_antigravity_quota_settings() {
        let mut cfg = sample();
        cfg.pollers.antigravity_user_agent = Some("antigravity/hub/2.24.0\r\nx: 1".into());
        assert!(cfg.validate().is_err());
        cfg.pollers.antigravity_user_agent = Some("antigravity/hub/2.24.0 linux/x64".into());
        assert!(cfg.validate().is_ok());
        for bad in [
            "ftp://example.invalid",
            "http://quota.example.invalid",
            "http://10.0.0.5:9",
            "https://quota.example.invalid/?key=1",
            "https://quota.example.invalid/#frag",
            "http://127.0.0.1:9?x=1",
            "not a url",
            "https://",
            "quota.example.invalid",
        ] {
            cfg.pollers.antigravity_quota_base_url = Some(bad.into());
            assert!(cfg.validate().is_err(), "{bad:?} accepted");
        }
        for ok in [
            "https://quota.example.invalid",
            "https://quota.example.invalid/prefix/",
            "http://127.0.0.1:9",
            "http://localhost:8080",
            "http://[::1]:9",
            "  ",
        ] {
            cfg.pollers.antigravity_quota_base_url = Some(ok.into());
            assert!(cfg.validate().is_ok(), "{ok:?} rejected");
        }
        let parsed: PollerConfig = toml::from_str(
            "antigravity_quota_base_url = \"http://127.0.0.1:9\"\nantigravity_user_agent = \"ua\"",
        )
        .unwrap();
        assert_eq!(
            parsed.antigravity_quota_base_url.as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert_eq!(parsed.antigravity_user_agent.as_deref(), Some("ua"));
        assert!(
            toml::from_str::<PollerConfig>("")
                .unwrap()
                .antigravity_quota_base_url
                .is_none()
        );
        assert!(
            toml::from_str::<PollerConfig>("")
                .unwrap()
                .antigravity_quota_summary
        );
        assert!(PollerConfig::default().antigravity_quota_summary);
        assert!(
            !toml::from_str::<PollerConfig>("antigravity_quota_summary = false")
                .unwrap()
                .antigravity_quota_summary
        );
        // Workspace per-model quota is on unless turned off.
        assert!(PollerConfig::default().antigravity_workspace_user_quota);
        assert!(
            toml::from_str::<PollerConfig>("")
                .unwrap()
                .antigravity_workspace_user_quota
        );
        assert!(
            !toml::from_str::<PollerConfig>("antigravity_workspace_user_quota = false")
                .unwrap()
                .antigravity_workspace_user_quota
        );
    }

    #[test]
    fn rejects_unknown_references() {
        let text = r#"
            [[models]]
            model = "m"
            [[models.tiers]]
            target = { kind = "api_provider_pool", providers = ["nope"] }
        "#;
        assert!(RouterConfig::parse(text).is_err());
    }

    #[test]
    fn json_config_supported_and_file_persist_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, sample().to_toml().unwrap()).unwrap();
        let store = ConfigStore::load(&path).unwrap();
        store
            .update(|c| {
                c.reset_policy.auto_consume_enabled = false;
                Ok(())
            })
            .unwrap();
        let reloaded = RouterConfig::load(&path).unwrap();
        assert!(!reloaded.reset_policy.auto_consume_enabled);
        let json = serde_json::to_string(&reloaded).unwrap();
        assert!(RouterConfig::parse(&json).is_ok());
    }

    const PRICE_FIELDS: [&str; 5] = [
        "input_per_mtok",
        "output_per_mtok",
        "cache_read_per_mtok",
        "cache_write_per_mtok",
        "per_image",
    ];

    /// Two providers: `ok` has no prices, `priced` has `pricing`.
    fn with_pricing(pricing: &str) -> CoreResult<RouterConfig> {
        RouterConfig::parse(&format!(
            r#"
            [[api_providers]]
            id = "ok"
            dialect = "openai_chat"
            base_url = "https://example.invalid/v1"

            [[api_providers]]
            id = "priced"
            dialect = "openai_chat"
            base_url = "https://example.invalid/v1"
            {pricing}
            "#
        ))
    }

    #[test]
    fn a_price_that_is_not_a_finite_number_from_zero_up_is_refused() {
        for field in PRICE_FIELDS {
            for bad in ["nan", "inf", "-inf", "-1.0"] {
                let err = with_pricing(&format!("[api_providers.pricing]\n{field} = {bad}"))
                    .expect_err(&format!("{field} = {bad}"))
                    .to_string();
                let want =
                    format!("api provider `priced` pricing.{field} must be a finite number >= 0");
                assert!(err.contains(&want), "{field} = {bad}: {err}");
            }
        }
    }

    #[test]
    fn zero_and_unset_prices_load() {
        for zero in ["0.0", "-0.0"] {
            for field in PRICE_FIELDS {
                let cfg = with_pricing(&format!("[api_providers.pricing]\n{field} = {zero}"));
                assert!(cfg.is_ok(), "{field} = {zero}: {cfg:?}");
            }
        }
        for unset in ["", "[api_providers.pricing]"] {
            let cfg = with_pricing(unset).unwrap();
            assert_eq!(cfg.api_providers[1].pricing, Pricing::default());
        }
        let example = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../pill-router.example.toml"
        ));
        let cfg = RouterConfig::parse(example).unwrap();
        assert!(
            cfg.api_providers
                .iter()
                .any(|p| p.pricing.input_per_mtok > 0.0)
        );
    }

    #[test]
    fn an_update_to_a_bad_price_changes_neither_the_live_config_nor_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let store = ConfigStore::new(sample(), Some(path.clone())).unwrap();
        store
            .update(|c| {
                c.api_providers[0].pricing.input_per_mtok = 3.0;
                Ok(())
            })
            .unwrap();
        let (live, file) = (store.current(), std::fs::read_to_string(&path).unwrap());
        let revision = store.revision();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            let err = store
                .update(|c| {
                    c.api_providers[0].pricing.input_per_mtok = bad;
                    Ok(())
                })
                .expect_err(&format!("{bad}"))
                .to_string();
            assert!(
                err.contains("api provider `api-a` pricing.input_per_mtok"),
                "{bad}: {err}"
            );
            assert_eq!(store.current(), live, "{bad}");
            assert_eq!(store.revision(), revision, "{bad}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), file, "{bad}");
        }
    }

    fn set_mcp(c: &mut RouterConfig) -> CoreResult<()> {
        c.auth.mcp = McpAuthMode::BearerTokens;
        Ok(())
    }

    fn set_weight(c: &mut RouterConfig) -> CoreResult<()> {
        c.api_providers[0].weight = 7;
        Ok(())
    }

    /// The two processes of a hot swap: neither undoes the other's change.
    #[test]
    fn two_stores_on_one_file_keep_each_others_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, sample().to_toml().unwrap()).unwrap();
        let (a, b) = (
            ConfigStore::load(&path).unwrap(),
            ConfigStore::load(&path).unwrap(),
        );
        a.update(set_mcp).unwrap();
        let after = b.update(set_weight).unwrap();
        assert_eq!(*after, *b.current());
        for c in [&*after, &RouterConfig::load(&path).unwrap()] {
            assert_eq!(c.auth.mcp, McpAuthMode::BearerTokens);
            assert_eq!(c.api_providers[0].weight, 7);
        }
    }

    #[test]
    fn a_hand_edit_followed_at_once_by_an_update_survives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let store = ConfigStore::new(sample(), Some(path.clone())).unwrap();
        store.update(|_| Ok(())).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut edited = sample();
        set_mcp(&mut edited).unwrap();
        std::fs::write(&path, edited.to_toml().unwrap()).unwrap();
        // The content decides, whatever the file's time says.
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        store.update(set_weight).unwrap();
        let file = RouterConfig::load(&path).unwrap();
        assert_eq!(file, *store.current());
        assert_eq!(file.auth.mcp, McpAuthMode::BearerTokens);
        assert_eq!(file.api_providers[0].weight, 7);
    }

    /// A panic before a hand edit is live leaves it to be read again: a save
    /// from the portal keeps it.
    #[test]
    fn a_hand_edit_whose_reload_panics_survives_the_next_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, sample().to_toml().unwrap()).unwrap();
        let store = ConfigStore::load(&path).unwrap();
        let before = store.current();
        let mut edited = sample();
        set_mcp(&mut edited).unwrap();
        // Loads, with a warning.
        edited.pollers.anthropic_base_url = "http://plain.example".into();
        std::fs::write(&path, edited.to_toml().unwrap()).unwrap();

        let log = crate::test_log::TestLog::panicking_at("requests to it are refused");
        let reload = std::panic::AssertUnwindSafe(|| store.refresh());
        assert!(std::panic::catch_unwind(reload).is_err());
        drop(log);
        assert_eq!(store.current(), before);

        store.update(set_weight).unwrap();
        let file = RouterConfig::load(&path).unwrap();
        assert_eq!(file, *store.current());
        assert_eq!(file.auth.mcp, McpAuthMode::BearerTokens);
        assert_eq!(file.api_providers[0].weight, 7);
    }

    /// The new process may save what the old one's version cannot read.
    #[test]
    fn a_handed_over_store_changes_no_file_it_cannot_know() {
        let good = sample().to_toml().unwrap();
        let unknown_value = good.replace(r#"portal = "none""#, r#"portal = "passkey""#);
        let unknown_setting = good.replace("[auth]\n", "[auth]\npasskeys_only = true\n");
        for changed in [Some(&unknown_value), Some(&unknown_setting), None] {
            assert_ne!(changed, Some(&good));
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("c.toml");
            std::fs::write(&path, &good).unwrap();
            let store = ConfigStore::load(&path).unwrap();
            store.set_handed_over(true);
            store.follow_after_handover().unwrap();
            match changed {
                Some(text) => std::fs::write(&path, text).unwrap(),
                None => std::fs::remove_file(&path).unwrap(),
            }
            assert!(store.follow_after_handover().is_err(), "{changed:?}");
            let refused = store.update(set_weight).unwrap_err();
            assert!(matches!(refused, CoreError::Conflict(_)), "{refused}");
            assert_eq!(std::fs::read_to_string(&path).ok().as_ref(), changed);

            // The file loads again.
            std::fs::write(&path, &good).unwrap();
            store.follow_after_handover().unwrap();
            assert_eq!(store.update(set_weight).unwrap().api_providers[0].weight, 7);
        }
    }

    #[test]
    fn an_ordinary_store_saves_over_a_file_that_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        std::fs::write(&path, sample().to_toml().unwrap()).unwrap();
        let store = ConfigStore::load(&path).unwrap();
        // Also one that takes its swap back.
        store.set_handed_over(true);
        store.set_handed_over(false);
        std::fs::write(&path, "[auth]\nportal = \"passkey\"\n").unwrap();
        let before = store.current();
        store.follow_after_handover().unwrap();
        assert!(store.refresh().is_err());
        assert_eq!(store.current(), before);
        store.update(set_weight).unwrap();
        let file = RouterConfig::load(&path).unwrap();
        assert_eq!(file.auth, sample().auth);
        assert_eq!(file.api_providers[0].weight, 7);
    }

    /// It was there before, but may mean something else by now.
    #[test]
    fn a_setting_unknown_from_the_start_locks_a_handed_over_store_too() {
        let good = sample().to_toml().unwrap();
        let with = |on: bool| good.replace("[auth]\n", &format!("[auth]\npasskeys_only = {on}\n"));
        // No file at first: the other process writes the first one.
        for at_start in [Some(with(false)), None] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("c.toml");
            let store = match &at_start {
                Some(text) => {
                    std::fs::write(&path, text).unwrap();
                    ConfigStore::load(&path).unwrap()
                }
                None => ConfigStore::new(sample(), Some(path.clone())).unwrap(),
            };
            store.set_handed_over(true);
            assert_eq!(store.follow_after_handover().is_err(), at_start.is_some());
            std::fs::write(&path, with(true)).unwrap();
            // The first look at it, and one that finds it unchanged.
            for _ in 0..2 {
                assert!(store.follow_after_handover().is_err(), "{at_start:?}");
                assert!(store.update(set_weight).is_err(), "{at_start:?}");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), with(true));
        }
    }

    #[test]
    fn an_unknown_setting_locks_nothing_in_an_ordinary_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let text = "typo = 1\n".to_string() + &sample().to_toml().unwrap();
        std::fs::write(&path, &text).unwrap();
        let store = ConfigStore::load(&path).unwrap();
        store.follow_after_handover().unwrap();
        std::fs::write(&path, text + "\n# edited\n").unwrap();
        assert!(store.refresh().unwrap());
        store.follow_after_handover().unwrap();
        assert_eq!(store.update(set_weight).unwrap().api_providers[0].weight, 7);
    }

    #[test]
    fn unknown_settings_are_found_wherever_they_are() {
        for (known, unknown) in [
            (
                "[auth]\napi = \"none\"\n",
                "a = 1\n[auth]\napi = \"none\"\n",
            ),
            (
                "[auth]\napi = \"none\"\n",
                "[auth]\napi = \"none\"\nb = 2\n",
            ),
            (
                "[[accounts]]\nid = \"x\"\nprovider = \"codex\"\n",
                "[[accounts]]\nid = \"x\"\nprovider = \"codex\"\nc = [3]\n",
            ),
            (r#"{"auth": {"api": "none"}}"#, r#"{"auth": {"b": 2}}"#),
        ] {
            for (text, want) in [(known, false), (unknown, true)] {
                RouterConfig::parse(text).unwrap();
                assert_eq!(has_unknown_setting(text), want, "{text}");
            }
        }
        assert!(!has_unknown_setting(&sample().to_toml().unwrap()));
    }

    /// A bad URL that came by hand is a stored one to the next update.
    #[test]
    fn an_update_is_checked_against_the_file_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let store = ConfigStore::new(sample(), Some(path.clone())).unwrap();
        store.update(|_| Ok(())).unwrap();
        std::fs::write(&path, BAD_URLS).unwrap();
        let after = store.update(set_weight).unwrap();
        assert_eq!(after.api_providers[0].id, "userinfo");
        assert_eq!(after.api_providers[0].weight, 7);
    }

    #[test]
    fn resource_ids_are_strict() {
        for ok in ["a", "cc-1", "x_y", "0abc", &"a".repeat(64)] {
            assert!(validate_resource_id("account", ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "A",
            "Cc-1",
            "-a",
            "_a",
            "a/b",
            "..",
            "a.b",
            "a b",
            &"a".repeat(65),
        ] {
            assert!(validate_resource_id("account", bad).is_err(), "{bad}");
        }
        let text = "[[accounts]]\nid = \"CC-1\"\nprovider = \"codex\"\n";
        assert!(RouterConfig::parse(text).is_err());
    }

    #[test]
    fn loopback_bind_detection() {
        for b in ["127.0.0.1:8317", "localhost:1", "[::1]:80", "127.1.2.3:9"] {
            assert!(is_loopback_bind(b), "{b}");
        }
        for b in ["0.0.0.0:8317", "[::]:80", "192.168.1.2:1", "example.com:80"] {
            assert!(!is_loopback_bind(b), "{b}");
        }
    }

    #[test]
    fn failed_persist_does_not_publish() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the config file should be makes the write fail.
        let path = dir.path().join("missing").join("c.toml");
        let store = ConfigStore::new(sample(), Some(path)).unwrap();
        assert!(
            store
                .update(|c| {
                    c.reset_policy.auto_consume_enabled = false;
                    Ok(())
                })
                .is_err()
        );
        assert!(store.current().reset_policy.auto_consume_enabled);
    }

    #[test]
    fn signin_section_parses_and_secret_survives_persist_only_on_disk() {
        let text = r#"
            [signin.antigravity]
            client_id = "ag-client"
            client_secret = "ag-secret-value"
            scopes = ["s1", "s2"]

            [signin.claude_code]
            redirect_uri = "https://example.invalid/cb"
        "#;
        let cfg = RouterConfig::parse(text).unwrap();
        let ag = cfg.signin.antigravity.as_ref().unwrap();
        assert_eq!(ag.client_id.as_deref(), Some("ag-client"));
        assert_eq!(ag.secret().unwrap().expose(), "ag-secret-value");
        assert_eq!(
            cfg.signin
                .claude_code
                .as_ref()
                .unwrap()
                .redirect_uri
                .as_deref(),
            Some("https://example.invalid/cb")
        );
        // Every non-file output redacts the secret.
        assert!(!format!("{cfg:?}").contains("ag-secret-value"));
        assert!(
            !serde_json::to_string(&cfg)
                .unwrap()
                .contains("ag-secret-value")
        );
        assert!(!cfg.to_toml().unwrap().contains("ag-secret-value"));

        for ext in ["toml", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("c.{ext}"));
            let store = ConfigStore::new(cfg.clone(), Some(path.clone())).unwrap();
            store
                .update(|c| {
                    c.reset_policy.auto_consume_enabled = false;
                    Ok(())
                })
                .unwrap();
            let back = RouterConfig::load(&path).unwrap();
            assert_eq!(back.signin, cfg.signin, "{ext}");
            assert!(!back.reset_policy.auto_consume_enabled);
        }
    }

    #[test]
    fn example_config_with_a_signin_secret_round_trips_through_its_file() {
        let example = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../pill-router.example.toml"
        ));
        let mut cfg = RouterConfig::parse(example).unwrap();
        cfg.signin.antigravity = Some(SigninProviderConfig {
            client_id: Some("ag-client.example".into()),
            client_secret: Some(SecretString::new("ag-round-trip-secret".to_string())),
            ..Default::default()
        });
        for ext in ["toml", "json"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("c.{ext}"));
            let store = ConfigStore::new(cfg.clone(), Some(path.clone())).unwrap();
            store.update(|_| Ok(())).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("ag-round-trip-secret"), "{ext}");
            assert!(!text.contains(crate::secret::REDACTED), "{ext}: {text}");
            let back = RouterConfig::load(&path).unwrap();
            assert_eq!(back, cfg, "{ext}");
            assert_eq!(
                back.signin
                    .antigravity
                    .as_ref()
                    .and_then(|a| a.secret())
                    .map(|s| s.expose().to_string())
                    .as_deref(),
                Some("ag-round-trip-secret")
            );
            // A second save of the reloaded file is stable.
            let store = ConfigStore::load(&path).unwrap();
            store.update(|_| Ok(())).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{ext}");
        }
    }

    #[test]
    fn redaction_marker_is_not_a_secret_and_empty_signin_is_omitted() {
        let cfg =
            RouterConfig::parse("[signin.antigravity]\nclient_secret = \"[REDACTED]\"\n").unwrap();
        assert!(cfg.signin.antigravity.as_ref().unwrap().secret().is_none());
        assert!(
            !RouterConfig::default()
                .to_toml()
                .unwrap()
                .contains("signin")
        );
    }

    #[test]
    fn harness_binary_resolution_order() {
        use crate::provider::SubscriptionProvider as P;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude-code-acp");
        std::fs::write(&bin, "").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        let none = |_: &str| None::<String>;

        // PATH fallback across candidate names.
        let b = resolve_harness_binary(P::ClaudeCode, None, none, Some(&path));
        assert_eq!(b.path, bin.display().to_string());
        assert!(b.args.is_empty());
        // Nothing found: the primary default name, for a clear error.
        let b = resolve_harness_binary(P::Codex, None, none, Some(&path));
        assert_eq!(b.path, "codex-acp");
        // Configured binary wins verbatim.
        let custom = HarnessBinary {
            path: "/opt/x".into(),
            args: vec!["--a".into()],
        };
        let b = resolve_harness_binary(P::ClaudeCode, Some(&custom), none, Some(&path));
        assert_eq!(b, custom);
        // Provider env override beats PATH.
        let env = |k: &str| (k == "ANTIGRAVITY_ACP_EXECUTABLE").then(|| "/opt/agy".to_string());
        let b = resolve_harness_binary(P::Antigravity, None, env, Some(&path));
        assert_eq!(b.path, "/opt/agy");
        assert_eq!(b.args, P::Antigravity.default_harness_args());
        let b = resolve_harness_binary(P::Muse, None, none, None);
        assert_eq!((b.path.as_str(), b.args), ("muse", vec!["acp".to_string()]));
        let env = |k: &str| (k == "GROK_EXECUTABLE").then(|| "/opt/grok".to_string());
        let b = resolve_harness_binary(P::Grok, None, env, Some(&path));
        assert_eq!(b.path, "/opt/grok");
        assert_eq!(b.args, P::Grok.default_harness_args());
    }

    #[test]
    fn max_tool_calls_per_message_round_trips() {
        let toml_for = |extra: &str| {
            format!(
                r#"
                [[api_providers]]
                id = "chat"
                dialect = "openai_chat"
                base_url = "http://127.0.0.1:1/v1"
                [api_providers.transforms]
                inline_remote_images = true
                {extra}
                "#
            )
        };
        // Absent: `None`, and not written back out.
        let cfg = RouterConfig::parse(&toml_for("")).unwrap();
        let t = &cfg.api_providers[0].transforms;
        assert_eq!(t.max_tool_calls_per_message, None);
        assert!(t.inline_remote_images);
        assert!(
            !cfg.to_toml()
                .unwrap()
                .contains("max_tool_calls_per_message")
        );
        let j = serde_json::to_value(t).unwrap();
        assert!(j.get("max_tool_calls_per_message").is_none());

        // Present: `Some(32)` through TOML and JSON round trips.
        let cfg = RouterConfig::parse(&toml_for("max_tool_calls_per_message = 32")).unwrap();
        let t = cfg.api_providers[0].transforms.clone();
        assert_eq!(t.max_tool_calls_per_message, Some(32));
        let again = RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap();
        assert_eq!(again.api_providers[0].transforms, t);
        let j = serde_json::to_value(&t).unwrap();
        assert_eq!(j["max_tool_calls_per_message"], 32);
        let back: ParamTransforms = serde_json::from_value(j).unwrap();
        assert_eq!(back, t);
        // A partial JSON object (MCP upsert) defaults the rest.
        let partial: ParamTransforms =
            serde_json::from_value(serde_json::json!({"max_tool_calls_per_message": 8})).unwrap();
        assert_eq!(partial.max_tool_calls_per_message, Some(8));
        assert!(!partial.strip_thinking_fields);
    }

    #[test]
    fn send_reasoning_content_is_off_and_unwritten_by_default() {
        let toml = |extra: &str| {
            format!(
                "[[api_providers]]\nid = \"chat\"\ndialect = \"openai_chat\"\n\
                 base_url = \"http://127.0.0.1:1/v1\"\n[api_providers.transforms]\n{extra}"
            )
        };
        for off in ["", "send_reasoning_content = false"] {
            let cfg = RouterConfig::parse(&toml(off)).unwrap();
            let t = &cfg.api_providers[0].transforms;
            assert_eq!(*t, ParamTransforms::default());
            assert!(!cfg.to_toml().unwrap().contains("send_reasoning_content"));
            let j = serde_json::to_value(t).unwrap();
            assert!(j.get("send_reasoning_content").is_none());
        }
        let cfg = RouterConfig::parse(&toml("send_reasoning_content = true")).unwrap();
        let t = &cfg.api_providers[0].transforms;
        assert!(t.send_reasoning_content);
        let again = RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap();
        assert_eq!(again.api_providers[0].transforms, *t);
        assert_eq!(
            serde_json::to_value(t).unwrap()["send_reasoning_content"],
            true
        );
    }

    #[test]
    fn response_format_is_unwritten_by_default_and_checked() {
        let toml = |extra: &str| {
            format!(
                "[[api_providers]]\nid = \"chat\"\ndialect = \"openai_chat\"\n\
                 base_url = \"http://127.0.0.1:1/v1\"\ntransforms = {{ {extra} }}\n"
            )
        };
        for off in ["", "response_format = {}"] {
            let cfg = RouterConfig::parse(&toml(off)).unwrap();
            let t = &cfg.api_providers[0].transforms;
            assert_eq!(*t, ParamTransforms::default());
            assert_eq!(t.response_format_for("kimi-k3"), None);
            assert!(!cfg.to_toml().unwrap().contains("response_format"));
            let j = serde_json::to_value(t).unwrap();
            assert!(j.get("response_format").is_none());
        }

        let map =
            r#"response_format = { "kimi-k3" = "json_schema", "z-ai/glm-5.3" = "json_object" }"#;
        let cfg = RouterConfig::parse(&toml(map)).unwrap();
        let t = &cfg.api_providers[0].transforms;
        assert_eq!(
            t.response_format_for("kimi-k3"),
            Some(ResponseFormat::JsonSchema)
        );
        assert_eq!(
            t.response_format_for("z-ai/glm-5.3"),
            Some(ResponseFormat::JsonObject)
        );
        // No pattern but `"*"`, and that one is not set.
        for other in ["glm-5.3", "kimi-k3-fast", "KIMI-K3", "*"] {
            assert_eq!(t.response_format_for(other), None, "{other}");
        }
        let again = RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap();
        assert_eq!(again.api_providers[0].transforms, *t);
        let j = serde_json::to_value(t).unwrap();
        assert_eq!(
            j["response_format"],
            serde_json::json!({"kimi-k3": "json_schema", "z-ai/glm-5.3": "json_object"})
        );
        let back: ParamTransforms = serde_json::from_value(j).unwrap();
        assert_eq!(back, *t);

        let map = r#"response_format = { "*" = "json_object", "kimi-*" = "json_schema", "kimi-k3" = "json_schema" }"#;
        let cfg = RouterConfig::parse(&toml(map)).unwrap();
        let t = &cfg.api_providers[0].transforms;
        let of = |m| t.response_format_for(m);
        assert_eq!(of("kimi-k3"), Some(ResponseFormat::JsonSchema));
        assert_eq!(of("glm-5.3"), Some(ResponseFormat::JsonObject));
        // `"kimi-*"` is the id it spells, no wildcard: `"*"` decides.
        assert_eq!(of("kimi-k3-fast"), Some(ResponseFormat::JsonObject));

        for bad in ["\"text\"", "\"JSON_SCHEMA\"", "\"\"", "true"] {
            let map = format!("response_format = {{ \"m\" = {bad} }}");
            assert!(RouterConfig::parse(&toml(&map)).is_err(), "{bad}");
        }
    }

    #[test]
    fn catalog_and_discovery_default_off_the_wire_and_round_trip() {
        // Defaults: catalog on, discovery off, neither written back out.
        let cfg = sample();
        assert_eq!(cfg.catalog, CatalogConfig::default());
        assert!(cfg.catalog.enabled && cfg.catalog.wildcard_enabled);
        assert_eq!(
            (
                cfg.catalog.poll_interval_secs,
                cfg.catalog.stale_ttl_secs,
                cfg.catalog.negative_cache_ttl_secs
            ),
            (900, 86_400, 300)
        );
        assert!(!cfg.api_providers[0].discovery.enabled);
        let out = cfg.to_toml().unwrap();
        assert!(
            !out.contains("catalog") && !out.contains("discovery"),
            "{out}"
        );
        let j = serde_json::to_value(&cfg).unwrap();
        assert!(j.get("catalog").is_none());
        assert!(j["api_providers"][0].get("discovery").is_none());

        let text = r#"
            [[accounts]]
            id = "cx-1"
            provider = "codex"

            [[api_providers]]
            id = "paid"
            dialect = "openai_chat"
            base_url = "https://example.invalid/v1"
            [api_providers.discovery]
            enabled = true
            include = ["llama-*", "mistral-*"]
            exclude = ["*-preview"]
            models_path = "/models"

            [catalog]
            stale_ttl_secs = 3600
            negative_cache_ttl_secs = 0
            wildcard_enabled = false
            [[catalog.wildcards]]
            pattern = "gpt-*-mini"
            [[catalog.wildcards.tiers]]
            target = { kind = "subscription_pool", provider = "codex", accounts = ["cx-1"] }
            [[catalog.wildcards.tiers]]
            target = { kind = "api_provider_pool", providers = ["paid"] }
        "#;
        let cfg = RouterConfig::parse(text).unwrap();
        let d = &cfg.api_providers[0].discovery;
        assert!(d.enabled && d.accepts("llama-9") && !d.accepts("llama-9-preview"));
        assert!(!d.accepts("gpt-7"));
        assert_eq!(d.models_path.as_deref(), Some("/models"));
        assert_eq!(cfg.catalog.stale_ttl_secs, 3600);
        assert_eq!(cfg.catalog.poll_interval_secs, 900);
        assert!(!cfg.catalog.wildcard_enabled);
        assert_eq!(cfg.catalog.wildcards[0].tiers.len(), 2);
        let again = RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap();
        assert_eq!(again, cfg);
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(RouterConfig::parse(&json).unwrap(), cfg);
    }

    #[test]
    fn removed_models_and_the_directory_switch_are_unwritten_by_default_and_checked() {
        let mut cfg = sample();
        for out in [
            cfg.to_toml().unwrap(),
            serde_json::to_string(&cfg).unwrap(),
            {
                cfg.catalog.stale_ttl_secs = 60;
                cfg.to_toml().unwrap()
            },
        ] {
            assert!(
                !out.contains("removed_models") && !out.contains("models_dev"),
                "{out}"
            );
        }
        let cfg = RouterConfig::parse(
            "[catalog]\nmodels_dev = false\nremoved_models = [\"org/b\", \"a\", \"a\"]\n",
        )
        .unwrap();
        assert!(!cfg.catalog.models_dev);
        assert!(cfg.catalog.is_removed("a") && cfg.catalog.is_removed("org/b"));
        assert!(!cfg.catalog.is_removed("A") && !cfg.catalog.is_removed("org"));
        assert_eq!(RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap(), cfg);

        let with = |names: Vec<String>| {
            let mut c = RouterConfig::default();
            c.catalog.removed_models = names.into_iter().collect();
            c.validate()
        };
        let many = |n: usize| (0..n).map(|i| format!("m-{i}")).collect::<Vec<_>>();
        assert!(with(many(MAX_REMOVED_MODELS)).is_ok());
        assert!(with(many(MAX_REMOVED_MODELS + 1)).is_err());
        for bad in ["", " a", "a ", "a\nb", &"x".repeat(257)] {
            assert!(with(vec![bad.to_string()]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_routes_name_and_context_window_are_unwritten_by_default_and_checked() {
        let mut cfg = sample();
        let out = cfg.to_toml().unwrap();
        assert!(!out.contains("display_name") && !out.contains("context_window"));
        cfg.models[0].display_name = Some("Größe 9".into());
        cfg.models[0].context_window = Some(MAX_CONTEXT_WINDOW);
        cfg.validate().unwrap();
        let again = RouterConfig::parse(&cfg.to_toml().unwrap()).unwrap();
        assert_eq!(again.models, cfg.models);
        for bad in ["", " a", "a\tb", &"x".repeat(129)] {
            let mut c = cfg.clone();
            c.models[0].display_name = Some(bad.to_string());
            assert!(c.validate().is_err(), "{bad:?}");
        }
        for bad in [0, MAX_CONTEXT_WINDOW + 1] {
            let mut c = cfg.clone();
            c.models[0].context_window = Some(bad);
            assert!(c.validate().is_err(), "{bad}");
        }
        use crate::Modality::{Image, Pdf, Text};
        for (inputs, ok) in [
            (vec![], true),
            (vec![Text, Image, Pdf], true),
            (vec![Text, Pdf, Text], false),
        ] {
            let mut c = cfg.clone();
            c.models[0].input_modalities = Some(inputs.clone());
            assert_eq!(c.validate().is_ok(), ok, "{inputs:?}");
        }
    }

    #[test]
    fn a_file_that_repeats_an_input_type_loads_with_each_once() {
        use crate::Modality::{Audio, Pdf, Text};
        let mut cfg = sample();
        // Keys are never written out, so they would not come back.
        cfg.api_providers[0].api_keys.clear();
        cfg.models[0].input_modalities = Some(vec![Pdf, Text, Pdf, Audio, Text]);
        assert!(cfg.validate().is_err(), "a write is still refused");
        let toml = cfg.to_toml().unwrap();
        let json = serde_json::to_string(&cfg).unwrap();
        cfg.models[0].input_modalities = Some(vec![Pdf, Text, Audio]);
        for text in [toml, json] {
            assert_eq!(RouterConfig::parse(&text).unwrap(), cfg, "{text}");
        }
    }

    #[test]
    fn catalog_validation_rejects_bad_settings() {
        let base = r#"
            [[accounts]]
            id = "cx-1"
            provider = "codex"
            [[api_providers]]
            id = "paid"
            dialect = "openai_chat"
            base_url = "https://example.invalid/v1"
        "#;
        let wildcard = |pattern: &str, target: &str| {
            format!(
                "{base}\n[[catalog.wildcards]]\npattern = {pattern:?}\n[[catalog.wildcards.tiers]]\ntarget = {target}\n"
            )
        };
        let sub = r#"{ kind = "subscription_pool", provider = "codex" }"#;
        for bad in [
            format!("{base}\n[catalog]\npoll_interval_secs = 0\n"),
            format!("{base}\n[catalog]\nstale_ttl_secs = 0\n"),
            wildcard("", sub),
            wildcard("gpt-exact", sub),
            wildcard("gpt- *", sub),
            wildcard(&format!("{}*", "a".repeat(200)), sub),
            wildcard(
                "gpt-*",
                r#"{ kind = "subscription_pool", provider = "codex", accounts = ["nope"] }"#,
            ),
            wildcard(
                "gpt-*",
                r#"{ kind = "subscription_pool", provider = "claude_code", accounts = ["cx-1"] }"#,
            ),
            wildcard(
                "gpt-*",
                r#"{ kind = "api_provider_pool", providers = ["nope"] }"#,
            ),
            wildcard("gpt-*", r#"{ kind = "api_provider_pool", providers = [] }"#),
            format!("{base}\n[[catalog.wildcards]]\npattern = \"gpt-*\"\ntiers = []\n"),
            format!("{base}\n[api_providers.discovery]\ninclude = [\"\"]\n"),
            format!("{base}\n[api_providers.discovery]\nexclude = [\" x-*\"]\n"),
            format!("{base}\n[api_providers.discovery]\ninclude = [\"x-* \"]\n"),
        ] {
            assert!(RouterConfig::parse(&bad).is_err(), "accepted:\n{bad}");
        }
        assert!(RouterConfig::parse(&wildcard("gpt-*", sub)).is_ok());
        assert!(
            RouterConfig::parse(&format!(
                "{base}\n[catalog]\nnegative_cache_ttl_secs = 0\nenabled = false\n"
            ))
            .is_ok()
        );
    }

    #[test]
    fn discovery_models_path_must_stay_on_the_provider_host() {
        let with_path = |path: &str| {
            format!(
                r#"
                [[api_providers]]
                id = "paid"
                dialect = "openai_chat"
                base_url = "https://example.invalid/v1"
                [api_providers.discovery]
                enabled = true
                models_path = {path:?}
                "#
            )
        };
        for ok in [
            "models",
            "/models",
            "/v1/models",
            "v1beta/models",
            "api/v2/models.json",
        ] {
            assert!(
                RouterConfig::parse(&with_path(ok)).is_ok(),
                "rejected {ok:?}"
            );
        }
        for bad in [
            "",
            " /models",
            "/models ",
            "/mod els",
            "/models\t",
            "https://evil.invalid/models",
            "//evil.invalid/models",
            "/../models",
            "/v1/../../models",
            "..",
            "/models?key=x",
            "/models#x",
            "\\\\evil\\models",
            "@evil.example/models",
            "/v1@evil.example/models",
            "/%2e%2e/models",
            "%2F%2Fevil.example/models",
        ] {
            let err = RouterConfig::parse(&with_path(bad))
                .unwrap_err()
                .to_string();
            assert!(err.contains("discovery.models_path"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn route_speeds_are_validated_and_round_trip() {
        let with = |speeds: &str, default: &str| {
            format!(
                r#"
                [[accounts]]
                id = "cx"
                provider = "codex"
                [[models]]
                model = "gpt-9"
                {speeds}
                {default}
                [[models.tiers]]
                target = {{ kind = "subscription_pool", provider = "codex" }}
                "#
            )
        };
        let ok = RouterConfig::parse(&with(
            r#"speeds = ["standard", "fast"]"#,
            r#"default_speed = "standard""#,
        ))
        .unwrap();
        assert_eq!(ok.models[0].speeds, vec!["standard", "fast"]);
        assert_eq!(ok.models[0].default_speed.as_deref(), Some("standard"));
        let back = RouterConfig::parse(&ok.to_toml().unwrap()).unwrap();
        assert_eq!(back.models[0], ok.models[0]);
        let plain = RouterConfig::parse(&with("", "")).unwrap();
        let text = plain.to_toml().unwrap();
        assert!(!text.contains("speed"), "{text}");
        // Standard only, and a lone default, are both allowed.
        RouterConfig::parse(&with(r#"speeds = ["standard"]"#, "")).unwrap();
        RouterConfig::parse(&with("", r#"default_speed = "fast""#)).unwrap();
        for (speeds, default, want) in [
            (r#"speeds = ["priority"]"#, "", "speed `priority`"),
            (r#"speeds = ["Fast"]"#, "", "speed `Fast`"),
            (r#"speeds = ["fast", "fast"]"#, "", "twice"),
            (
                r#"speeds = ["standard"]"#,
                r#"default_speed = "fast""#,
                "not one of its speeds",
            ),
            ("", r#"default_speed = "turbo""#, "default_speed `turbo`"),
        ] {
            let err = RouterConfig::parse(&with(speeds, default))
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{speeds} {default}: {err}");
        }
    }

    #[test]
    fn route_efforts_are_validated_and_round_trip() {
        let with = |efforts: &str, default: &str| {
            format!(
                r#"
                [[accounts]]
                id = "cx"
                provider = "codex"
                [[models]]
                model = "gpt-9"
                {efforts}
                {default}
                [[models.tiers]]
                target = {{ kind = "subscription_pool", provider = "codex" }}
                "#
            )
        };
        let ok = RouterConfig::parse(&with(
            r#"efforts = ["low", "medium", "high"]"#,
            r#"default_effort = "medium""#,
        ))
        .unwrap();
        assert_eq!(ok.models[0].efforts, vec!["low", "medium", "high"]);
        assert_eq!(ok.models[0].default_effort.as_deref(), Some("medium"));
        let back = RouterConfig::parse(&ok.to_toml().unwrap()).unwrap();
        assert_eq!(back.models[0], ok.models[0]);
        // Omitted when unset.
        let plain = RouterConfig::parse(&with("", "")).unwrap();
        let text = plain.to_toml().unwrap();
        assert!(
            !text.contains("efforts") && !text.contains("default_effort"),
            "{text}"
        );
        // A lone default is allowed (provider efforts fill the list).
        RouterConfig::parse(&with("", r#"default_effort = "high""#)).unwrap();
        for (efforts, default, want) in [
            (r#"efforts = ["High"]"#, "", "effort `High`"),
            (r#"efforts = [""]"#, "", "effort ``"),
            (r#"efforts = ["low", "low"]"#, "", "twice"),
            (
                r#"efforts = ["low"]"#,
                r#"default_effort = "high""#,
                "not one of its efforts",
            ),
            ("", r#"default_effort = "Max!""#, "default_effort"),
        ] {
            let err = RouterConfig::parse(&with(efforts, default))
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{efforts} {default}: {err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn persisted_config_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        let store = ConfigStore::new(sample(), Some(path.clone())).unwrap();
        store.update(|_| Ok(())).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn api_auth_headers_let_custom_headers_replace_dialect_ones_without_duplicates() {
        let provider = |dialect: &str, headers: &str| -> ApiProviderConfig {
            toml::from_str(&format!(
                "id = \"p\"\ndialect = \"{dialect}\"\nbase_url = \"https://h.example.invalid\"\n[headers]\n{headers}"
            ))
            .unwrap()
        };
        let names = |h: &[(String, String)]| -> Vec<String> {
            h.iter().map(|(k, _)| k.to_ascii_lowercase()).collect()
        };

        let openai = provider("openai_chat", "");
        let h = api_auth_headers(&openai, Some("k1"), None);
        assert_eq!(h, vec![("authorization".into(), "Bearer k1".into())]);

        // A custom `Authorization` wins over the key, case-insensitively.
        let custom = provider(
            "openai_chat",
            "Authorization = \"Token t\"\nX-Extra = \"1\"",
        );
        let h = api_auth_headers(&custom, Some("k1"), None);
        assert_eq!(names(&h), vec!["authorization", "x-extra"]);
        assert!(h.contains(&("Authorization".into(), "Token t".into())));
        // Keyless providers that authenticate with a custom header.
        let h = api_auth_headers(&custom, None, None);
        assert_eq!(names(&h), vec!["authorization", "x-extra"]);

        let anthropic = provider("anthropic_messages", "Anthropic-Version = \"2099-01-01\"");
        let h = api_auth_headers(&anthropic, Some("k2"), Some("b1"));
        assert_eq!(
            names(&h),
            vec!["x-api-key", "anthropic-beta", "anthropic-version"]
        );
        assert!(h.contains(&("Anthropic-Version".into(), "2099-01-01".into())));
        let plain = provider("anthropic_messages", "");
        let h = api_auth_headers(&plain, Some("k2"), None);
        assert_eq!(
            h,
            vec![
                ("x-api-key".into(), "k2".into()),
                ("anthropic-version".into(), ANTHROPIC_API_VERSION.into())
            ]
        );

        let gemini = provider("gemini_native", "");
        let h = api_auth_headers(&gemini, Some("k3"), None);
        assert_eq!(h, vec![("x-goog-api-key".into(), "k3".into())]);
    }

    #[test]
    fn affinity_warm_session_knobs_default_and_parse_partially() {
        let d = AffinityConfig::default();
        assert!(d.prefer_same_org_failover);
        assert_eq!(d.five_hour_headroom_floor_pct, 15.0);
        assert_eq!(d.max_warm_sessions_per_account, 12);
        assert_eq!(d.effective_five_hour_headroom_floor_pct(), 15.0);

        // An older `[affinity]` section keeps every new default.
        let c = RouterConfig::parse("[affinity]\nshort_lock_wait_ms = 5000\n").unwrap();
        assert_eq!(c.affinity.short_lock_wait_ms, 5000);
        assert_eq!(c.affinity.session_ttl_secs, 3600);
        assert!(c.affinity.prefer_same_org_failover);
        assert_eq!(c.affinity.five_hour_headroom_floor_pct, 15.0);
        assert_eq!(c.affinity.max_warm_sessions_per_account, 12);
        // No `[affinity]` section at all.
        assert_eq!(RouterConfig::parse("").unwrap().affinity, d);

        let c = RouterConfig::parse(
            "[affinity]\nprefer_same_org_failover = false\nfive_hour_headroom_floor_pct = 0.0\nmax_warm_sessions_per_account = 0\n",
        )
        .unwrap();
        assert!(!c.affinity.prefer_same_org_failover);
        assert_eq!(c.affinity.effective_five_hour_headroom_floor_pct(), 0.0);
        assert_eq!(c.affinity.max_warm_sessions_per_account, 0);

        for (raw, want) in [
            (-5.0, 0.0),
            (f64::NAN, 0.0),
            (0.0, 0.0),
            (22.5, 22.5),
            (100.0, 100.0),
            (250.0, 100.0),
            (f64::INFINITY, 100.0),
        ] {
            let a = AffinityConfig {
                five_hour_headroom_floor_pct: raw,
                ..AffinityConfig::default()
            };
            assert_eq!(a.effective_five_hour_headroom_floor_pct(), want, "{raw}");
        }
    }

    #[test]
    fn modality_table_errors_name_the_real_key() {
        for (table, label) in [
            (
                "[subscriptions.claude_code.acp_input_modalities]",
                "subscriptions.claude_code.acp_input_modalities keys",
            ),
            (
                "[subscriptions.claude_code.input_modalities]",
                "subscriptions.claude_code.input_modalities keys",
            ),
        ] {
            let err = RouterConfig::parse(&format!("{table}\n\" claude-*\" = [\"pdf\"]\n"))
                .unwrap_err()
                .to_string();
            assert!(err.contains(label), "{err}");
        }
    }

    const MOCK_SECRET: &str = "sk-mock-0123456789abcdef";

    /// The error of a config that does not load, which must not repeat the
    /// mock secret in it.
    fn refused(text: &str) -> String {
        assert!(text.contains("mock") || text.contains("9876543210"));
        let err = RouterConfig::parse(text).expect_err(text);
        for shown in [err.to_string(), format!("{err:?}")] {
            assert!(!shown.contains("mock"), "{text}\n{shown}");
            assert!(!shown.contains("9876543210"), "{text}\n{shown}");
        }
        err.to_string()
    }

    #[test]
    fn a_config_that_is_not_valid_is_refused_without_repeating_it() {
        for (line, column) in [
            (format!("api_keys = [\"{MOCK_SECRET}\", \"open"), None),
            (format!("api_keys = [{MOCK_SECRET}]"), Some(13)),
            (
                format!("\"{MOCK_SECRET}\" = 1\n\"{MOCK_SECRET}\" = 2"),
                None,
            ),
        ] {
            let err = refused(&format!("[[api_providers]]\nid = \"p\"\n{line}\n"));
            assert!(err.contains("not valid TOML"), "{err}");
            assert!(err.contains("line "), "{err}");
            if let Some(column) = column {
                assert!(err.contains(&format!("line 3, column {column}: ")), "{err}");
            }
        }
        let err = refused(&format!(
            "{{\"api_providers\": [\n{{\"api_keys\": [\"{MOCK_SECRET}\",]}}]}}"
        ));
        assert_eq!(
            err,
            "configuration error: line 2, column 42: not valid JSON: trailing comma"
        );
        refused(&format!("{{\"{MOCK_SECRET}\": {MOCK_SECRET}}}"));
    }

    #[test]
    fn a_setting_of_the_wrong_type_is_named_without_its_value() {
        let provider = "[[api_providers]]\nid = \"p\"\ndialect = \"openai_chat\"\n\
                        base_url = \"https://p.example/v1\"\n";
        assert_eq!(
            refused(&format!("{provider}api_keys = \"{MOCK_SECRET}\"\n")),
            "configuration error: line 5, column 12: api_providers[0].api_keys: expected a sequence"
        );
        assert_eq!(
            refused("[signin.antigravity]\nclient_secret = 9876543210\n"),
            "configuration error: line 2, column 17: signin.antigravity.client_secret: \
             expected a string"
        );
    }

    #[test]
    fn a_json_setting_of_the_wrong_type_is_named_without_its_value() {
        for (json, named) in [
            (
                format!(r#"{{"api_providers": [{{"api_keys": "{MOCK_SECRET}"}}]}}"#),
                "api_providers[0].api_keys: expected a sequence",
            ),
            (
                r#"{"signin": {"antigravity": {"client_secret": 9876543210}}}"#.into(),
                "signin.antigravity.client_secret: expected a string",
            ),
        ] {
            let err = refused(&json);
            assert!(err.contains("error: line 1, column "), "{err}");
            assert!(err.ends_with(named), "{err}");
        }
    }

    /// A secret in the wrong place, and one worded like the error around it.
    #[test]
    fn no_refusal_repeats_a_name_or_value_from_the_file() {
        let provider = "[[api_providers]]\nid = \"p\"\nbase_url = \"https://p.example/v1\"\n";
        for (text, named) in [
            (
                format!("[sound]\n{MOCK_SECRET} = 1\n"),
                "line 2, column 1: sound: unknown setting, expected one of `enabled`",
            ),
            (
                format!("{{\"sound\": {{\"{MOCK_SECRET}\": 1}}}}"),
                ": sound: unknown setting, expected one of `enabled`",
            ),
            (
                format!("{provider}dialect = \"openai_chat\"\nheaders = {{ {MOCK_SECRET} = 1 }}\n"),
                ": api_providers[0].headers.*: expected a string",
            ),
            (
                format!("[harness.binaries.{MOCK_SECRET}]\npath = \"x\"\n"),
                ": harness.binaries.*: expected one of `claude_code`",
            ),
            (
                format!("[subscriptions.codex.input_modalities]\n{MOCK_SECRET} = 1\n"),
                ": subscriptions.*.input_modalities.*: expected a sequence",
            ),
            (
                format!("{provider}dialect = \"{MOCK_SECRET}, expected {MOCK_SECRET}\"\n"),
                ": api_providers[0].dialect: expected one of `openai_chat`",
            ),
            (
                format!(
                    "[[models]]\nmodel = \"m\"\n[[models.tiers]]\ntarget = {{ kind = \"{MOCK_SECRET}\" }}\n"
                ),
                ": models[0].tiers[0].target",
            ),
            (
                format!("[[accounts]]\nplan_tier = \"{MOCK_SECRET}\"\n"),
                "accounts[0]: missing field `id`",
            ),
        ] {
            let err = refused(&text);
            assert!(err.contains(named), "{text}\n{err}");
        }
    }

    #[test]
    fn a_wrong_type_in_valid_json_is_not_called_invalid_json() {
        for (json, named) in [
            (
                r#"{"api_providers": [{"id": "p", "dialect": 9876543210}]}"#,
                "api_providers[0].dialect: this value is not accepted",
            ),
            (
                r#"{"reset_policy": {"per_grant": {"mock_grant": 5}}}"#,
                "reset_policy.per_grant.*: this value is not accepted",
            ),
        ] {
            let err = refused(json);
            assert!(err.contains("error: line 1, column "), "{err}");
            assert!(err.ends_with(named), "{err}");
        }
    }

    /// These ask for a value the way another one does.
    macro_rules! shape_as {
        ($($to:ident: $($from:ident)+;)+) => {$($(
            fn $from<V: serde::de::Visitor<'de>>(self, v: V) -> Result<V::Value, ShapeError> {
                self.$to(v)
            }
        )+)+};
    }

    /// Stands in for a config file with every setting in it, one entry in each
    /// list and map: it answers what the config's types ask for. `named` gets
    /// the path of every map whose keys can be any text.
    struct Shape<'a> {
        at: String,
        named: &'a std::cell::RefCell<Vec<String>>,
    }

    type ShapeError = serde::de::value::Error;

    impl<'de> serde::Deserializer<'de> for Shape<'_> {
        type Error = ShapeError;

        /// A type that wants to see the value first. The path of an error
        /// ends there, so no name in it is ever shown.
        fn deserialize_any<V: serde::de::Visitor<'de>>(self, v: V) -> Result<V::Value, ShapeError> {
            let value = match self.at.rsplit('.').next() {
                Some("target") => serde_json::json!({"kind": "api_provider_pool", "providers": []}),
                Some("network") => serde_json::Value::Null,
                _ => panic!("{}: give this setting a value here", self.at),
            };
            value.deserialize_any(v).map_err(serde::de::Error::custom)
        }

        fn deserialize_bool<V: serde::de::Visitor<'de>>(
            self,
            v: V,
        ) -> Result<V::Value, ShapeError> {
            v.visit_bool(true)
        }

        fn deserialize_u64<V: serde::de::Visitor<'de>>(self, v: V) -> Result<V::Value, ShapeError> {
            v.visit_u64(1)
        }

        serde::forward_to_deserialize_any! {
            char bytes byte_buf unit unit_struct tuple tuple_struct identifier ignored_any
        }

        fn deserialize_string<V: serde::de::Visitor<'de>>(
            self,
            v: V,
        ) -> Result<V::Value, ShapeError> {
            v.visit_str("x")
        }

        fn deserialize_option<V: serde::de::Visitor<'de>>(
            self,
            v: V,
        ) -> Result<V::Value, ShapeError> {
            v.visit_some(self)
        }

        fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            v: V,
        ) -> Result<V::Value, ShapeError> {
            v.visit_newtype_struct(self)
        }

        fn deserialize_enum<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            variants: &'static [&'static str],
            v: V,
        ) -> Result<V::Value, ShapeError> {
            // The first variant only: a map inside a later one is not seen.
            v.visit_enum(serde::de::value::StrDeserializer::new(variants[0]))
        }

        fn deserialize_seq<V: serde::de::Visitor<'de>>(self, v: V) -> Result<V::Value, ShapeError> {
            v.visit_seq(ShapeEntries {
                names: vec![None].into_iter(),
                next: format!("{}[0]", self.at),
                of: self,
            })
        }

        fn deserialize_map<V: serde::de::Visitor<'de>>(self, v: V) -> Result<V::Value, ShapeError> {
            v.visit_map(ShapeEntries {
                names: vec![None].into_iter(),
                next: format!("{}.*", self.at),
                of: self,
            })
        }

        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            v: V,
        ) -> Result<V::Value, ShapeError> {
            let names: Vec<_> = fields.iter().copied().map(Some).collect();
            v.visit_map(ShapeEntries {
                names: names.into_iter(),
                next: String::new(),
                of: self,
            })
        }

        shape_as! {
            deserialize_u64: deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64
                deserialize_u8 deserialize_u16 deserialize_u32 deserialize_f32 deserialize_f64;
            deserialize_string: deserialize_str;
        }
    }

    /// The entries of one struct (each with its name), list or map.
    struct ShapeEntries<'a> {
        of: Shape<'a>,
        names: std::vec::IntoIter<Option<&'static str>>,
        next: String,
    }

    impl<'a> ShapeEntries<'a> {
        fn value(&self) -> Shape<'a> {
            Shape {
                at: self.next.clone(),
                named: self.of.named,
            }
        }
    }

    impl<'de> serde::de::SeqAccess<'de> for ShapeEntries<'_> {
        type Error = ShapeError;

        fn next_element_seed<T: serde::de::DeserializeSeed<'de>>(
            &mut self,
            seed: T,
        ) -> Result<Option<T::Value>, ShapeError> {
            match self.names.next() {
                Some(_) => seed.deserialize(self.value()).map(Some),
                None => Ok(None),
            }
        }
    }

    impl<'de> serde::de::MapAccess<'de> for ShapeEntries<'_> {
        type Error = ShapeError;

        fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
            &mut self,
            seed: K,
        ) -> Result<Option<K::Value>, ShapeError> {
            let Some(name) = self.names.next() else {
                return Ok(None);
            };
            let Some(name) = name else {
                let free = std::cell::Cell::new(false);
                let key = seed.deserialize(ShapeKey { free: &free })?;
                if free.get() {
                    self.of.named.borrow_mut().push(self.of.at.clone());
                }
                return Ok(Some(key));
            };
            self.next = match self.of.at.as_str() {
                "" => name.to_string(),
                at => format!("{at}.{name}"),
            };
            seed.deserialize(serde::de::value::StrDeserializer::new(name))
                .map(Some)
        }

        fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
            &mut self,
            seed: V,
        ) -> Result<V::Value, ShapeError> {
            seed.deserialize(self.value())
        }
    }

    /// A map's key: one of an enum's names, or any text (`free`).
    struct ShapeKey<'a> {
        free: &'a std::cell::Cell<bool>,
    }

    impl<'de> serde::Deserializer<'de> for ShapeKey<'_> {
        type Error = ShapeError;

        fn deserialize_any<V: serde::de::Visitor<'de>>(self, v: V) -> Result<V::Value, ShapeError> {
            self.free.set(true);
            v.visit_str("x")
        }

        fn deserialize_enum<V: serde::de::Visitor<'de>>(
            self,
            _: &'static str,
            variants: &'static [&'static str],
            v: V,
        ) -> Result<V::Value, ShapeError> {
            v.visit_enum(serde::de::value::StrDeserializer::new(variants[0]))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf option unit
            unit_struct newtype_struct seq tuple tuple_struct map struct identifier ignored_any
        }
    }

    /// Every map of the config whose entries are named in the file.
    fn maps_named_in_the_file() -> Vec<String> {
        let named = std::cell::RefCell::default();
        let at = String::new();
        RouterConfig::deserialize(Shape { at, named: &named }).unwrap();
        named.into_inner()
    }

    /// Found from the config's types, so a new map fails this until it is
    /// listed. One in a list or in another map does too: `setting_refusal`
    /// does not hide the names in those.
    #[test]
    fn every_map_named_in_the_file_is_listed() {
        let found = maps_named_in_the_file();
        let found: BTreeSet<&str> = found
            .iter()
            .map(|at| at.rsplit('.').next().unwrap())
            .collect();
        assert_eq!(found, BTreeSet::from(NAMED_IN_THE_FILE));
    }

    /// In letters that a setting's own name could have.
    #[test]
    fn no_name_in_any_map_of_the_config_is_repeated() {
        let maps = maps_named_in_the_file();
        assert!(maps.len() >= NAMED_IN_THE_FILE.len(), "{maps:?}");
        for at in maps {
            let mut config = serde_json::json!({"mock_secret_name": true});
            for name in at.rsplit('.') {
                config = match name.strip_suffix("[0]") {
                    Some(list) => serde_json::json!({ list: [config] }),
                    None if name == "*" => serde_json::json!({"codex": config}),
                    None => serde_json::json!({ name: config }),
                };
            }
            for text in [toml::to_string(&config).unwrap(), config.to_string()] {
                let err = refused(&text);
                assert!(err.contains(&format!(": {at}.*: ")), "{text}\n{err}");
            }
        }
    }
}
