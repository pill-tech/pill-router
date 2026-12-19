//! Who sent a request, as a closed, non-identifying class.
//!
//! The error ledger records it so a burst of failures can be traced to the
//! kind of client behind it. Only the enum is ever stored: never a raw
//! User-Agent, a session id, an account email or an address.

use serde::{Deserialize, Serialize};

use crate::routing::{SessionKey, SessionKeySource};

/// The client family behind a request.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum ClientFamily {
    /// The Codex CLI or another Codex surface (`originator: codex_*`).
    CodexCli,
    /// Claude Code (`claude-cli/...`), including the Agent SDK it powers.
    ClaudeCode,
    /// An OpenAI or Anthropic SDK (Stainless headers) or the AI SDK, used
    /// directly by a script or app.
    Sdk,
    /// A request whose client is none of the above (or names none).
    Other,
    /// No inbound request: a background poller or a harness-layer failure.
    #[default]
    Unknown,
}

impl ClientFamily {
    pub const ALL: [ClientFamily; 5] = [
        Self::CodexCli,
        Self::ClaudeCode,
        Self::Sdk,
        Self::Other,
        Self::Unknown,
    ];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::CodexCli => "codex-cli",
            Self::ClaudeCode => "claude-code",
            Self::Sdk => "sdk",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }

    /// The stored text back; anything unrecognized reads as `Unknown`.
    pub fn parse(s: &str) -> Self {
        Self::ALL
            .into_iter()
            .find(|f| f.as_str() == s)
            .unwrap_or(Self::Unknown)
    }
}

/// Classify a request by its headers (looked up by lowercase name).
///
/// Order matters: Claude Code is built on the Anthropic SDK and sends its
/// Stainless headers too, so the specific clients are matched before `sdk`.
pub fn classify_client<H>(header: H) -> ClientFamily
where
    H: Fn(&str) -> Option<String>,
{
    let get = |name: &str| {
        header(name)
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
    };
    let ua = get("user-agent").unwrap_or_default();
    let originator = get("originator").unwrap_or_default();
    if originator.starts_with("codex") || ua.starts_with("codex") {
        return ClientFamily::CodexCli;
    }
    if ua.starts_with("claude-cli/")
        || ua.starts_with("claude-code/")
        || get("x-claude-code-session-id").is_some()
    {
        return ClientFamily::ClaudeCode;
    }
    if get("x-stainless-lang").is_some()
        || [
            "openai/",
            "asyncopenai/",
            "anthropic/",
            "asyncanthropic/",
            "ai-sdk/",
        ]
        .iter()
        .any(|p| ua.starts_with(p))
    {
        return ClientFamily::Sdk;
    }
    ClientFamily::Other
}

/// The non-identifying caller of a request, as the error ledger records it:
/// its client family and where its session key came from (the source only,
/// never the key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ErrorCaller {
    pub client: ClientFamily,
    pub session_source: Option<SessionKeySource>,
}

impl ErrorCaller {
    /// No inbound request in scope.
    pub const NONE: Self = Self {
        client: ClientFamily::Unknown,
        session_source: None,
    };

    pub fn from_request<H>(header: H, session: Option<&SessionKey>) -> Self
    where
        H: Fn(&str) -> Option<String>,
    {
        Self {
            client: classify_client(header),
            session_source: session.map(|s| s.source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(headers: &[(&str, &str)]) -> ClientFamily {
        classify_client(|name: &str| {
            headers
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn classifier_table() {
        use ClientFamily::*;
        let cases: &[(&[(&str, &str)], ClientFamily)] = &[
            (&[], Other),
            (&[("user-agent", "   ")], Other),
            (&[("user-agent", "curl/8.5.0")], Other),
            (&[("user-agent", "python-httpx/0.27.0")], Other),
            (&[("user-agent", "opencode/1.0.0")], Other),
            (
                &[(
                    "user-agent",
                    "codex_cli_rs/0.179.0 (Linux 6.8; x86_64) xterm",
                )],
                CodexCli,
            ),
            (&[("originator", "codex_cli_rs")], CodexCli),
            (
                &[("originator", "codex_exec"), ("user-agent", "x")],
                CodexCli,
            ),
            (&[("user-agent", "codex_vscode/0.1.0")], CodexCli),
            (&[("user-agent", "Codex_CLI_RS/1.0")], CodexCli),
            (
                &[("user-agent", "claude-cli/2.1.0 (external, cli)")],
                ClaudeCode,
            ),
            (
                &[("user-agent", "claude-cli/2.1.0 (external, sdk-ts)")],
                ClaudeCode,
            ),
            // Claude Code sends the Anthropic SDK's Stainless headers too.
            (
                &[
                    ("user-agent", "claude-cli/2.1.0 (external, cli)"),
                    ("x-stainless-lang", "js"),
                ],
                ClaudeCode,
            ),
            (&[("x-claude-code-session-id", "s-1")], ClaudeCode),
            (&[("x-stainless-lang", "python")], Sdk),
            (&[("user-agent", "OpenAI/Python 1.55.0")], Sdk),
            (&[("user-agent", "Anthropic/JS 0.40.0")], Sdk),
            (&[("user-agent", "ai-sdk/openai/1.0.0")], Sdk),
            (&[("user-agent", "AsyncOpenAI/Python 1.55.0")], Sdk),
            (&[("user-agent", "AsyncAnthropic/Python 0.40.0")], Sdk),
            (&[("user-agent", "openai-compatible-proxy/1.0")], Other),
        ];
        for (headers, want) in cases {
            assert_eq!(classify(headers), *want, "{headers:?}");
        }
    }

    #[test]
    fn stored_text_round_trips_and_matches_serde() {
        for f in ClientFamily::ALL {
            assert_eq!(ClientFamily::parse(f.as_str()), f);
            assert_eq!(
                serde_json::to_value(f).unwrap(),
                serde_json::Value::String(f.as_str().into())
            );
        }
        assert_eq!(ClientFamily::parse("bogus"), ClientFamily::Unknown);
    }

    #[test]
    fn caller_keeps_only_the_session_source() {
        let key = SessionKey {
            value: "conversation-secret".into(),
            source: SessionKeySource::Header,
            field: "x-session-id".into(),
        };
        let c = ErrorCaller::from_request(|_: &str| None, Some(&key));
        assert_eq!(c.client, ClientFamily::Other);
        assert_eq!(c.session_source, Some(SessionKeySource::Header));
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("conversation-secret"), "{json}");
        assert_eq!(ErrorCaller::default(), ErrorCaller::NONE);
    }
}
