//! Error type for the ACP crate.

use chrono::{DateTime, Utc};
use pill_router_core::CoreError;
use pill_router_core::routing::{HarnessRejection, LockKind};
use serde_json::json;
use thiserror::Error;

use crate::protocol::{RpcError, codes};

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("no subscription capacity for `{0}`")]
    NoCapacity(String),
    #[error("unknown model `{0}`")]
    UnknownModel(String),
    #[error("unknown session `{0}`")]
    SessionNotFound(String),
    #[error("harness error: {0}")]
    Harness(String),
    /// The account's credential was rejected and it needs a fresh sign-in;
    /// routing skips it until then.
    #[error("account `{account_id}` needs sign-in: {reason}")]
    NeedsSignin { account_id: String, reason: String },
    /// The account hit a usage limit: `kind` says how long to lock it.
    #[error("quota exhausted: {message}")]
    Quota {
        message: String,
        kind: LockKind,
        resets_at: Option<DateTime<Utc>>,
    },
    /// No harness could serve the session (missing binary, crash, transport
    /// failure, rejected model). Never a reason to lock an account for hours.
    #[error("harness unavailable: {0}")]
    Unavailable(String),
    /// Every candidate harness rejected the model itself (`session/set_model`
    /// or its model option refused it). Scoped to the model: no account is
    /// locked as a whole, and callers answer a client error, not a retry.
    /// The [`HarnessRejection`] says how a caller that owns the locks (the
    /// proxy, for a pinned session) locks the pair: read from the harness's
    /// own words, which the client-safe message no longer holds.
    #[error("model unsupported: {0}")]
    ModelUnsupported(String, HarnessRejection),
    /// Every usable account for the model is at its concurrent session limit
    /// (`acp.max_concurrent_sessions_per_account`). Not the account's fault:
    /// callers move on without locking it.
    #[error("every account for `{0}` is at its concurrent session limit")]
    AtCapacity(String),
    #[error("{0}")]
    Rpc(RpcError),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("sign-in error: {0}")]
    Signin(String),
    /// The account left the config while this worked on it: nobody's failure.
    /// The router writes no error row and no lock for it; a session goes on to
    /// its next account, and a pinned one hands this to its caller. The text
    /// names the account, so it is never shown to a client.
    #[error("{}account `{account_id}` was removed during its {during}", .during.prefix())]
    AccountRemoved {
        account_id: String,
        during: AccountWork,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Core(#[from] CoreError),
}

/// What a client is told of an [`AcpError::AccountRemoved`].
pub const ACCOUNT_GONE: &str = "the subscription account is no longer configured";

/// What an account was removed during ([`AcpError::AccountRemoved`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountWork {
    Signin,
    Poll,
    HarnessStart,
}

impl AccountWork {
    fn prefix(self) -> &'static str {
        match self {
            AccountWork::Signin => "sign-in error: ",
            AccountWork::Poll | AccountWork::HarnessStart => "harness error: ",
        }
    }
}

impl std::fmt::Display for AccountWork {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AccountWork::Signin => "sign-in",
            AccountWork::Poll => "poll",
            AccountWork::HarnessStart => "harness start",
        })
    }
}

impl AcpError {
    pub(crate) fn removed(account_id: &str, during: AccountWork) -> Self {
        AcpError::AccountRemoved {
            account_id: account_id.to_string(),
            during,
        }
    }

    pub fn to_rpc(&self) -> RpcError {
        match self {
            AcpError::NoCapacity(_) | AcpError::UnknownModel(_) => {
                RpcError::new(codes::NO_CAPACITY, self.to_string())
            }
            AcpError::SessionNotFound(_) => {
                RpcError::new(codes::SESSION_NOT_FOUND, self.to_string())
            }
            AcpError::Quota {
                kind, resets_at, ..
            } => quota_rpc(self.to_string(), *kind, *resets_at),
            AcpError::ModelUnsupported(..) => {
                RpcError::new(codes::INVALID_PARAMS, self.to_string())
            }
            AcpError::Unavailable(_) | AcpError::AtCapacity(_) => {
                RpcError::new(codes::NO_CAPACITY, self.to_string())
            }
            AcpError::Rpc(e) => e.clone(),
            AcpError::NeedsSignin { .. } => RpcError::internal(self.to_string()),
            AcpError::AccountRemoved { .. } => RpcError::new(codes::NO_CAPACITY, ACCOUNT_GONE),
            _ => RpcError::internal(self.to_string()),
        }
    }
}

/// A `QUOTA_EXHAUSTED` RPC error carrying the lock kind and reset time.
pub fn quota_rpc(
    message: impl Into<String>,
    kind: LockKind,
    resets_at: Option<DateTime<Utc>>,
) -> RpcError {
    let mut data = json!({"lockKind": kind});
    if let Some(t) = resets_at {
        data["resetsAt"] = json!(t);
    }
    RpcError::new(codes::QUOTA_EXHAUSTED, message).with_data(data)
}

pub type AcpResult<T> = Result<T, AcpError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_never_reads_which_account_was_removed() {
        for during in [
            AccountWork::Signin,
            AccountWork::Poll,
            AccountWork::HarnessStart,
        ] {
            let e = AcpError::removed("acct-7", during);
            assert!(e.to_string().contains("acct-7"));
            assert_eq!(e.to_rpc().message, ACCOUNT_GONE);
        }
    }
}
