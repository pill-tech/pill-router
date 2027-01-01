//! Subscription execution backend abstraction (served by the ACP harness router).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;
use pill_router_core::AccountConfig;
use pill_router_core::routing::{HarnessRejection, SessionKey};
use thiserror::Error;

use crate::canonical::{CanonicalRequest, ErrorKind, StreamEvent};

/// Per-attempt execution context.
#[derive(Debug, Clone)]
pub struct ExecContext {
    /// Private/unlogged request.
    pub private: bool,
    pub session: Option<SessionKey>,
    /// Stamp for the monotonic 429 lock guard.
    pub sent_at: DateTime<Utc>,
    /// Canonical model the request routes to.
    pub model: String,
    /// Model name the client asked for (canonical name or alias): the only
    /// model name client-facing messages and synthesized fields may carry.
    pub requested_model: String,
    /// The canonical speed the client asked for
    /// ([`requested_speed`](crate::speed::requested_speed)); `None`: none.
    pub speed: Option<&'static str>,
    /// Where the backend reports the speed the attempt runs at, once its
    /// harness session is set up (left empty: standard). The engine reads
    /// it when the reply commits, so a harness that turns its speed down
    /// before any output is reported at the slower speed.
    pub speed_used: SpeedSlot,
}

/// The speed an attempt runs at, as its backend reports it: set when its
/// harness session is set up, and lowered when the harness turns the
/// speed down before any output.
#[derive(Debug, Clone, Default)]
pub struct SpeedSlot(std::sync::Arc<parking_lot::Mutex<Option<&'static str>>>);

impl SpeedSlot {
    /// Report the speed the attempt runs at.
    pub fn set(&self, speed: &'static str) {
        *self.0.lock() = Some(speed);
    }

    /// The speed reported so far (`None`: none).
    pub fn get(&self) -> Option<&'static str> {
        *self.0.lock()
    }
}

#[derive(Debug, Clone, Error, PartialEq)]
pub enum ExecError {
    #[error("quota exhausted{}", at_suffix("resets at", .reset_at))]
    QuotaExhausted { reset_at: Option<DateTime<Utc>> },
    /// Short-lived rate limit: lock the target briefly (until `retry_at` when known).
    #[error("rate limited{}", at_suffix("retry at", .retry_at))]
    RateLimited { retry_at: Option<DateTime<Utc>> },
    /// This target cannot serve this request (e.g. client-side tools on a
    /// harness route): skip it without locking it.
    #[error("unsupported on this target: {0}")]
    Unsupported(String),
    /// The harness's prompt cannot hold a media part of this kind (its
    /// advertised capabilities forbid the block): the proxy skips the
    /// target (`media_unsupported`) without locking it. Never a drop.
    #[error("{0} input cannot reach this harness")]
    MediaUnsupported(String),
    #[error("transient upstream failure: {0}")]
    Transient(String),
    /// The account's sign-in was refused: the proxy flags it and moves on.
    #[error("{0}")]
    Auth(String),
    /// The target's harness rejected the requested model (its model
    /// selection refused it, or the turn failed naming the model as
    /// unknown). Scoped to the (account, model) pair: the proxy locks only
    /// that pair, fails over, and answers a client error when every target
    /// refused. The message is client-safe (it names only the model the
    /// client asked for); the [`HarnessRejection`], read from the harness's
    /// own words, says how long the pair is locked.
    #[error("model unsupported on this target: {0}")]
    ModelUnsupported(String, HarnessRejection),
    /// The target is healthy but has no free slot right now (e.g. a harness
    /// account at its concurrent session limit): move on to the next target
    /// at once, without locking or penalising this one.
    #[error("target busy: {0}")]
    Busy(String),
    #[error("fatal backend failure: {0}")]
    Fatal(String),
    #[error("request rejected: {0}")]
    Client(String),
}

/// ` (<label> <RFC 3339 time>)` when the time is known, else nothing: a
/// client or log line never sees a Rust `None`.
fn at_suffix(label: &str, at: &Option<DateTime<Utc>>) -> String {
    at.map(|t| {
        format!(
            " ({label} {})",
            t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )
    })
    .unwrap_or_default()
}

impl ExecError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            ExecError::QuotaExhausted { .. } => ErrorKind::QuotaExhausted,
            ExecError::Transient(_) | ExecError::RateLimited { .. } | ExecError::Busy(_) => {
                ErrorKind::Transient
            }
            ExecError::Auth(_) => ErrorKind::Auth,
            ExecError::Fatal(_) | ExecError::Unsupported(_) | ExecError::MediaUnsupported(_) => {
                ErrorKind::Other
            }
            ExecError::Client(_) | ExecError::ModelUnsupported(..) => ErrorKind::Invalid,
        }
    }
}

/// A quota reset that is still ahead of `now`. A reset already in the past
/// is dropped, so the hard lock falls back to its default length instead of
/// being installed already expired.
pub fn future_reset(reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    reset_at.filter(|&t| t > now)
}

/// Why harness (ACP) targets are skipped for requests with client-side tools.
pub const CLIENT_TOOLS_UNSUPPORTED: &str = "client tools unsupported on subscription harness route";

pub type CanonicalStream = BoxStream<'static, Result<StreamEvent, ExecError>>;

/// Serves a subscription account for HTTP clients (e.g. through its ACP harness).
#[async_trait]
pub trait SubscriptionBackend: Send + Sync {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError>;

    /// Run an image-generation prompt (`/v1/images/generations`). A backend
    /// may also surface images its harness tools produce here, which chat
    /// requests must never see; by default it is [`Self::execute`].
    async fn execute_images(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        self.execute(account, req, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn limit_errors_never_print_a_missing_time() {
        assert_eq!(
            ExecError::RateLimited { retry_at: None }.to_string(),
            "rate limited"
        );
        assert_eq!(
            ExecError::QuotaExhausted { reset_at: None }.to_string(),
            "quota exhausted"
        );
        let at = Utc.with_ymd_and_hms(2026, 12, 13, 9, 30, 0).unwrap();
        assert_eq!(
            ExecError::RateLimited { retry_at: Some(at) }.to_string(),
            "rate limited (retry at 2026-12-13T09:30:00Z)"
        );
        assert_eq!(
            ExecError::QuotaExhausted { reset_at: Some(at) }.to_string(),
            "quota exhausted (resets at 2026-12-13T09:30:00Z)"
        );
        for e in [
            ExecError::RateLimited { retry_at: None },
            ExecError::QuotaExhausted { reset_at: Some(at) },
        ] {
            assert!(!e.to_string().contains("None"));
            assert!(!e.to_string().contains("Some("));
        }
    }
}
