//! Subscription providers, API dialects and model-family classification.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::CoreError;

/// First-party subscription harnesses pill-router can pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionProvider {
    ClaudeCode,
    Codex,
    Antigravity,
    Muse,
    Grok,
}

impl SubscriptionProvider {
    pub const ALL: [SubscriptionProvider; 5] = [
        SubscriptionProvider::ClaudeCode,
        SubscriptionProvider::Codex,
        SubscriptionProvider::Antigravity,
        SubscriptionProvider::Muse,
        SubscriptionProvider::Grok,
    ];

    /// Compliance invariant: only Claude Code, Codex and Grok may ever run
    /// through the opt-in raw HTTP OAuth executors. Antigravity and Muse are
    /// strictly ACP-only.
    ///
    /// Says only that the account's switch may be on. Who renews its token is
    /// [`Self::renews_over_http`].
    pub const fn supports_http_oauth(&self) -> bool {
        match self {
            SubscriptionProvider::ClaudeCode
            | SubscriptionProvider::Codex
            | SubscriptionProvider::Grok => true,
            SubscriptionProvider::Antigravity | SubscriptionProvider::Muse => false,
        }
    }

    /// Whether the router renews an account's token itself, by sending its
    /// refresh token to the provider's token endpoint. Never Grok's, whatever
    /// its switch says: its CLI is the only one that does.
    pub const fn renews_over_http(&self) -> bool {
        matches!(
            self,
            SubscriptionProvider::ClaudeCode | SubscriptionProvider::Codex
        )
    }

    /// Whether an account signs in through the provider's own CLI, which
    /// writes (and later renews) the credential file in the account's home.
    pub const fn signs_in_with_cli(&self) -> bool {
        matches!(
            self,
            SubscriptionProvider::Muse | SubscriptionProvider::Grok
        )
    }

    /// `http_oauth_enabled` for an account a sign-in adds, when the caller
    /// does not choose. Claude Code accounts serve tool-calling clients, which
    /// only the HTTP OAuth plane can carry, so they start on it; every other
    /// provider starts ACP-only. Never applies to accounts already configured.
    pub const fn new_account_http_oauth_default(&self) -> bool {
        matches!(self, SubscriptionProvider::ClaudeCode)
    }

    /// Validate an `http_oauth_enabled` request against the compliance invariant.
    pub fn check_http_oauth(&self, enabled: bool) -> Result<(), CoreError> {
        if enabled && !self.supports_http_oauth() {
            return Err(CoreError::Compliance(format!(
                "{self} is ACP-only; http_oauth_enabled cannot be turned on"
            )));
        }
        Ok(())
    }

    pub const fn as_str(&self) -> &'static str {
        match self {
            SubscriptionProvider::ClaudeCode => "claude_code",
            SubscriptionProvider::Codex => "codex",
            SubscriptionProvider::Antigravity => "antigravity",
            SubscriptionProvider::Muse => "muse",
            SubscriptionProvider::Grok => "grok",
        }
    }

    /// Default binary name of the provider's ACP server (see
    /// [`SubscriptionProvider::harness_binary_candidates`] for `PATH` fallbacks).
    pub const fn default_harness_binary(&self) -> &'static str {
        match self {
            SubscriptionProvider::ClaudeCode => "claude-agent-acp",
            SubscriptionProvider::Codex => "codex-acp",
            SubscriptionProvider::Antigravity => {
                if cfg!(windows) {
                    "agy_acp_server.exe"
                } else {
                    "agy_acp_server.par"
                }
            }
            SubscriptionProvider::Muse => "muse",
            SubscriptionProvider::Grok => "grok",
        }
    }

    /// Binary names searched on `PATH`, in order, when no binary is configured.
    pub const fn harness_binary_candidates(&self) -> &'static [&'static str] {
        match self {
            SubscriptionProvider::ClaudeCode => &["claude-agent-acp", "claude-code-acp"],
            SubscriptionProvider::Codex => &["codex-acp"],
            SubscriptionProvider::Antigravity => {
                if cfg!(windows) {
                    &["agy_acp_server.exe", "agy_acp_server.par", "agy_acp_server"]
                } else {
                    &["agy_acp_server.par", "agy_acp_server", "agy_acp_server.exe"]
                }
            }
            SubscriptionProvider::Muse => &["muse"],
            SubscriptionProvider::Grok => &["grok"],
        }
    }

    /// Environment variable that points at the provider's ACP server binary.
    pub const fn harness_binary_env(&self) -> Option<&'static str> {
        match self {
            SubscriptionProvider::Antigravity => Some("ANTIGRAVITY_ACP_EXECUTABLE"),
            SubscriptionProvider::Grok => Some("GROK_EXECUTABLE"),
            _ => None,
        }
    }

    /// Default ACP launch arguments for the provider's ACP server.
    pub fn default_harness_args(&self) -> Vec<String> {
        match self {
            SubscriptionProvider::Muse => vec!["acp".to_string()],
            // `--no-leader`: a process of its own, never one shared with
            // another account (or left running) in the background.
            SubscriptionProvider::Grok => ["--no-auto-update", "agent", "--no-leader", "stdio"]
                .map(String::from)
                .to_vec(),
            // Linux builds run as the invoking user only with an empty `--uid`.
            SubscriptionProvider::Antigravity if cfg!(target_os = "linux") => {
                vec!["--uid=".to_string()]
            }
            _ => Vec::new(),
        }
    }

    /// Whether redeemed grants restart the 7d clock (OpenAI semantics).
    pub const fn grants_restart_week(&self) -> bool {
        matches!(self, SubscriptionProvider::Codex)
    }
}

impl fmt::Display for SubscriptionProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SubscriptionProvider {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "claude_code" | "claude" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "antigravity" => Ok(Self::Antigravity),
            "muse" => Ok(Self::Muse),
            "grok" => Ok(Self::Grok),
            other => Err(CoreError::Invalid(format!("unknown provider `{other}`"))),
        }
    }
}

/// Wire dialect spoken by a custom API provider (or a client request).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiDialect {
    OpenaiChat,
    OpenaiResponses,
    AnthropicMessages,
    GeminiNative,
}

impl ApiDialect {
    pub const fn as_str(&self) -> &'static str {
        match self {
            ApiDialect::OpenaiChat => "openai_chat",
            ApiDialect::OpenaiResponses => "openai_responses",
            ApiDialect::AnthropicMessages => "anthropic_messages",
            ApiDialect::GeminiNative => "gemini_native",
        }
    }
}

impl fmt::Display for ApiDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reasoning family used to scope thought signatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Claude,
    Gemini,
    Openai,
    Grok,
    Other,
}

impl ModelFamily {
    /// Classify a model id into its signature family.
    pub fn classify(model: &str) -> ModelFamily {
        let m = model.to_ascii_lowercase();
        let m = m.rsplit('/').next().unwrap_or(&m);
        if m.starts_with("claude")
            || m.contains("opus")
            || m.contains("sonnet")
            || m.contains("haiku")
        {
            ModelFamily::Claude
        } else if m.starts_with("gemini") || m.starts_with("gemma") {
            ModelFamily::Gemini
        } else if m.starts_with("gpt")
            || m.starts_with("o1")
            || m.starts_with("o3")
            || m.starts_with("o4")
            || m.starts_with("codex")
            || m.starts_with("chatgpt")
        {
            ModelFamily::Openai
        } else if m.starts_with("grok") {
            ModelFamily::Grok
        } else {
            ModelFamily::Other
        }
    }

    pub const fn as_str(&self) -> &'static str {
        match self {
            ModelFamily::Claude => "claude",
            ModelFamily::Gemini => "gemini",
            ModelFamily::Openai => "openai",
            ModelFamily::Grok => "grok",
            ModelFamily::Other => "other",
        }
    }

    /// Signatures are only portable within one concrete family; `Other` never matches.
    pub fn compatible_with(&self, other: &ModelFamily) -> bool {
        self == other && *self != ModelFamily::Other
    }
}

/// The release a Grok model id names (`grok-4.7` for `x-ai/grok-4.7`,
/// `grok-4.7-latest` and `grok-4.7-20261201`): its last path segment,
/// lowercased, without the `-latest` or date suffix xAI's aliases add. Any
/// other suffix names another model and stays. `None` for other families.
pub fn grok_release(model: &str) -> Option<String> {
    if ModelFamily::classify(model) != ModelFamily::Grok {
        return None;
    }
    let m = model.to_ascii_lowercase();
    let m = m.rsplit('/').next().unwrap_or(&m);
    let is_alias =
        |s: &str| s == "latest" || (s.len() >= 4 && s.bytes().all(|c| c.is_ascii_digit()));
    Some(match m.rsplit_once('-') {
        Some((release, suffix)) if is_alias(suffix) => release.to_string(),
        _ => m.to_string(),
    })
}

/// Antigravity quota family for a model id (`claude_gpt`, `gemini_argon`, `gemini`).
///
/// Antigravity meters non-Google models in a shared `claude_gpt` family, the
/// flagship Gemini tier in `gemini_argon`, and remaining Gemini models in `gemini`.
pub fn antigravity_family(model: &str) -> String {
    let m = model.to_ascii_lowercase();
    match ModelFamily::classify(&m) {
        ModelFamily::Claude | ModelFamily::Openai => "claude_gpt".to_string(),
        ModelFamily::Gemini => {
            if m.contains("argon") || m.contains("pro") || m.contains("neon") {
                "gemini_argon".to_string()
            } else {
                "gemini".to_string()
            }
        }
        // Antigravity serves no Grok model.
        ModelFamily::Grok | ModelFamily::Other => "other".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compliance_invariant() {
        assert!(SubscriptionProvider::ClaudeCode.supports_http_oauth());
        assert!(SubscriptionProvider::Codex.supports_http_oauth());
        assert!(!SubscriptionProvider::Antigravity.supports_http_oauth());
        assert!(!SubscriptionProvider::Muse.supports_http_oauth());
        assert!(SubscriptionProvider::Grok.supports_http_oauth());
        assert!(SubscriptionProvider::Grok.check_http_oauth(true).is_ok());
        // Its switch never lets the router spend its refresh token.
        for p in SubscriptionProvider::ALL {
            let renews = matches!(
                p,
                SubscriptionProvider::ClaudeCode | SubscriptionProvider::Codex
            );
            assert_eq!(p.renews_over_http(), renews, "{p}");
        }
        assert!(
            SubscriptionProvider::Antigravity
                .check_http_oauth(true)
                .is_err()
        );
        assert!(SubscriptionProvider::Muse.check_http_oauth(true).is_err());
        assert!(SubscriptionProvider::Muse.check_http_oauth(false).is_ok());
        assert!(SubscriptionProvider::Codex.check_http_oauth(true).is_ok());
    }

    #[test]
    fn only_new_claude_code_accounts_default_to_http_oauth() {
        for p in SubscriptionProvider::ALL {
            assert_eq!(
                p.new_account_http_oauth_default(),
                p == SubscriptionProvider::ClaudeCode,
                "{p}"
            );
            // The default never breaks the compliance invariant.
            assert!(
                p.check_http_oauth(p.new_account_http_oauth_default())
                    .is_ok()
            );
        }
    }

    #[test]
    fn family_classification() {
        assert_eq!(
            ModelFamily::classify("claude-opus-5-5"),
            ModelFamily::Claude
        );
        assert_eq!(ModelFamily::classify("gemini-4-neon"), ModelFamily::Gemini);
        assert_eq!(ModelFamily::classify("gpt-6-astra"), ModelFamily::Openai);
        assert_eq!(
            ModelFamily::classify("vendor/claude-x"),
            ModelFamily::Claude
        );
        assert_eq!(ModelFamily::classify("llama-4"), ModelFamily::Other);
        assert!(!ModelFamily::Other.compatible_with(&ModelFamily::Other));
        assert!(!ModelFamily::Claude.compatible_with(&ModelFamily::Gemini));
    }

    #[test]
    fn grok_is_its_own_family() {
        for id in [
            "grok-4.7",
            "grok-5-beta",
            "x-ai/grok-5-beta",
            "openrouter/x-ai/grok-4.3",
            "Grok-4.5",
        ] {
            assert_eq!(ModelFamily::classify(id), ModelFamily::Grok, "{id}");
            // Antigravity meters no Grok model: it stays in no known family.
            assert_eq!(antigravity_family(id), "other", "{id}");
        }
        for id in ["not-grok-4.7", "grok/llama-4", "x-ai/other"] {
            assert_eq!(ModelFamily::classify(id), ModelFamily::Other, "{id}");
        }
        assert_eq!(ModelFamily::Grok.as_str(), "grok");
        assert_eq!(
            serde_json::to_value(ModelFamily::Grok).unwrap(),
            serde_json::json!("grok")
        );
        assert!(ModelFamily::Grok.compatible_with(&ModelFamily::Grok));
        for other in [
            ModelFamily::Claude,
            ModelFamily::Gemini,
            ModelFamily::Openai,
            ModelFamily::Other,
        ] {
            assert!(!ModelFamily::Grok.compatible_with(&other));
            assert!(!other.compatible_with(&ModelFamily::Grok));
        }
    }

    #[test]
    fn grok_releases_drop_only_alias_suffixes() {
        for (id, want) in [
            ("grok-4.7", Some("grok-4.7")),
            ("x-ai/Grok-4.7", Some("grok-4.7")),
            ("grok-4.7-latest", Some("grok-4.7")),
            ("grok-4.3-0415", Some("grok-4.3")),
            ("grok-4.7-20261201", Some("grok-4.7")),
            ("grok-5-beta", Some("grok-5-beta")),
            ("grok-5", Some("grok-5")),
            ("grok-4.7-fast", Some("grok-4.7-fast")),
            ("grok-4.20-multi-agent", Some("grok-4.20-multi-agent")),
            ("gpt-6-astra", None),
            ("llama-4", None),
        ] {
            assert_eq!(grok_release(id).as_deref(), want, "{id}");
        }
    }

    #[test]
    fn antigravity_families() {
        assert_eq!(antigravity_family("claude-opus-5-5"), "claude_gpt");
        assert_eq!(antigravity_family("gpt-6-astra"), "claude_gpt");
        assert_eq!(antigravity_family("gemini-4-neon"), "gemini_argon");
        assert_eq!(antigravity_family("gemini-3-flash"), "gemini");
    }

    #[test]
    fn nano_banana_3_is_a_shared_pool_gemini_model() {
        assert_eq!(
            ModelFamily::classify("gemini-nano-banana-3"),
            ModelFamily::Gemini
        );
        assert_eq!(
            ModelFamily::classify("google/gemini-nano-banana-3"),
            ModelFamily::Gemini
        );
        assert_eq!(antigravity_family("gemini-nano-banana-3"), "gemini");
    }

    #[test]
    fn default_harness_launch_contracts() {
        use SubscriptionProvider::*;
        assert_eq!(ClaudeCode.default_harness_binary(), "claude-agent-acp");
        assert!(ClaudeCode.default_harness_args().is_empty());
        assert_eq!(
            ClaudeCode.harness_binary_candidates(),
            &["claude-agent-acp", "claude-code-acp"]
        );
        assert_eq!(Codex.default_harness_binary(), "codex-acp");
        assert!(Codex.default_harness_args().is_empty());
        assert_eq!(Muse.default_harness_binary(), "muse");
        assert_eq!(Muse.default_harness_args(), vec!["acp"]);
        assert_eq!(Grok.default_harness_binary(), "grok");
        assert_eq!(
            Grok.default_harness_args(),
            ["--no-auto-update", "agent", "--no-leader", "stdio"]
        );
        assert_eq!(Grok.harness_binary_env(), Some("GROK_EXECUTABLE"));
        assert_eq!(
            Antigravity.harness_binary_env(),
            Some("ANTIGRAVITY_ACP_EXECUTABLE")
        );
        if cfg!(windows) {
            assert_eq!(Antigravity.default_harness_binary(), "agy_acp_server.exe");
        } else {
            assert_eq!(Antigravity.default_harness_binary(), "agy_acp_server.par");
        }
        if cfg!(target_os = "linux") {
            assert_eq!(Antigravity.default_harness_args(), vec!["--uid="]);
        } else {
            assert!(Antigravity.default_harness_args().is_empty());
        }
    }

    #[test]
    fn provider_parse_roundtrip() {
        for p in SubscriptionProvider::ALL {
            assert_eq!(p.as_str().parse::<SubscriptionProvider>().unwrap(), p);
        }
    }
}
