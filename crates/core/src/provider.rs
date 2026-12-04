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
}

impl SubscriptionProvider {
    pub const ALL: [SubscriptionProvider; 4] = [
        SubscriptionProvider::ClaudeCode,
        SubscriptionProvider::Codex,
        SubscriptionProvider::Antigravity,
        SubscriptionProvider::Muse,
    ];

    /// Compliance invariant: only Claude Code and Codex may ever run through the
    /// opt-in raw HTTP OAuth executors. Antigravity and Muse are strictly ACP-only.
    pub const fn supports_http_oauth(&self) -> bool {
        match self {
            SubscriptionProvider::ClaudeCode | SubscriptionProvider::Codex => true,
            SubscriptionProvider::Antigravity | SubscriptionProvider::Muse => false,
        }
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
        }
    }

    /// Default binary name of the official harness.
    pub const fn default_harness_binary(&self) -> &'static str {
        match self {
            SubscriptionProvider::ClaudeCode => "claude",
            SubscriptionProvider::Codex => "codex",
            SubscriptionProvider::Antigravity => "antigravity",
            SubscriptionProvider::Muse => "muse",
        }
    }

    /// Default ACP launch arguments for the official harness.
    pub fn default_harness_args(&self) -> Vec<String> {
        match self {
            SubscriptionProvider::Muse => vec!["acp".to_string()],
            _ => vec!["--acp".to_string()],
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
        } else {
            ModelFamily::Other
        }
    }

    pub const fn as_str(&self) -> &'static str {
        match self {
            ModelFamily::Claude => "claude",
            ModelFamily::Gemini => "gemini",
            ModelFamily::Openai => "openai",
            ModelFamily::Other => "other",
        }
    }

    /// Signatures are only portable within one concrete family; `Other` never matches.
    pub fn compatible_with(&self, other: &ModelFamily) -> bool {
        self == other && *self != ModelFamily::Other
    }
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
        ModelFamily::Other => "other".to_string(),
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
    fn antigravity_families() {
        assert_eq!(antigravity_family("claude-opus-5-5"), "claude_gpt");
        assert_eq!(antigravity_family("gpt-6-astra"), "claude_gpt");
        assert_eq!(antigravity_family("gemini-4-neon"), "gemini_argon");
        assert_eq!(antigravity_family("gemini-3-flash"), "gemini");
    }

    #[test]
    fn provider_parse_roundtrip() {
        for p in SubscriptionProvider::ALL {
            assert_eq!(p.as_str().parse::<SubscriptionProvider>().unwrap(), p);
        }
    }
}
