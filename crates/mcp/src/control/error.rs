use pill_router_core::CoreError;
use pill_router_core::model_sources::SourceState;
use serde_json::{Value, json};
use thiserror::Error;

/// Errors from control-plane operations, shared by MCP and the Admin API.
#[derive(Debug, Error)]
pub enum ControlError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0}")]
    Compliance(String),
    #[error("{0}")]
    Conflict(String),
    /// A model is not in a state its source can add or remove it from: what
    /// it is now, and the route that has it.
    #[error("{message}")]
    ModelState {
        message: String,
        state: SourceState,
        route: Option<String>,
    },
    #[error("{0}")]
    Upstream(String),
    #[error("{0}")]
    Internal(String),
    /// The operation does not exist for this target (e.g. no validation
    /// probe for a provider).
    #[error("{0}")]
    NotImplemented(String),
}

impl ControlError {
    pub fn kind(&self) -> &'static str {
        match self {
            ControlError::Invalid(_) => "invalid_request",
            ControlError::NotFound(_) => "not_found",
            ControlError::Compliance(_) => "compliance_violation",
            ControlError::Conflict(_) | ControlError::ModelState { .. } => "conflict",
            ControlError::Upstream(_) => "upstream_error",
            ControlError::Internal(_) => "internal_error",
            ControlError::NotImplemented(_) => "not_implemented",
        }
    }

    /// The Admin API's `error` object.
    pub fn body(&self) -> Value {
        let mut v = json!({"type": self.kind(), "message": self.to_string()});
        if let ControlError::ModelState { state, route, .. } = self {
            v["state"] = json!(state);
            if let Some(r) = route {
                v["route"] = json!(r);
            }
        }
        v
    }

    pub fn http_status(&self) -> u16 {
        match self {
            ControlError::Invalid(_) => 400,
            ControlError::NotFound(_) => 404,
            ControlError::Compliance(_) => 422,
            ControlError::Conflict(_) | ControlError::ModelState { .. } => 409,
            ControlError::Upstream(_) => 502,
            ControlError::Internal(_) => 500,
            ControlError::NotImplemented(_) => 501,
        }
    }
}

impl From<CoreError> for ControlError {
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::Compliance(m) => ControlError::Compliance(m),
            CoreError::NotFound(m) => ControlError::NotFound(m),
            CoreError::Invalid(m) | CoreError::NoCredential(m) | CoreError::Config(m) => {
                ControlError::Invalid(m)
            }
            CoreError::AlreadyRunning(m) | CoreError::Conflict(m) => ControlError::Conflict(m),
            // Never echo storage/vault internals to callers.
            CoreError::Vault(_) => ControlError::Internal("vault operation failed".into()),
            CoreError::Storage(_) => ControlError::Internal("storage operation failed".into()),
            CoreError::Io(_) => ControlError::Internal("io operation failed".into()),
            CoreError::Serde(e) => ControlError::Invalid(e.to_string()),
        }
    }
}

impl From<serde_json::Error> for ControlError {
    fn from(e: serde_json::Error) -> Self {
        ControlError::Invalid(e.to_string())
    }
}
