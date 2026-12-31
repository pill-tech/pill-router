//! pill-router ACP plane: the ACP-first subscription router, isolated harness
//! homes, remote sign-in, live quota pollers and grant redeemers.
//!
//! - [`router::AcpRouter`] routes ACP sessions through the shared model pool
//!   (quota bucket graph, strategies, 429 locks) with pre-first-output failover.
//! - [`transport`] serves ACP over stdio, HTTP (`POST /acp` + SSE) and WebSocket.
//! - [`harness::HarnessManager`] runs official harness binaries per account.
//! - [`signin::SigninManager`] runs PKCE and device sign-in for headless servers.
//! - [`pollers`] keeps quota buckets and banked grants fresh and redeems grants.
//! - [`catalog_sync::CatalogSync`] asks providers which models they serve.
//! - [`model_directory::ModelDirectory`] looks models up in the public
//!   models.dev file.

pub mod account_identity;
pub mod antigravity_project;
pub mod catalog_sync;
pub mod credentials;
pub mod error;
pub mod grok;
pub mod harness;
pub mod health;
pub mod model_directory;
mod outbound;
pub mod pollers;
pub mod probe;
pub mod process;
pub mod protocol;
mod removal;
pub mod router;
pub mod signin;
pub mod speed;
pub mod transport;
pub mod util;
pub mod validation;

pub use catalog_sync::{
    CatalogSync, PreviewError, PreviewModel, ProviderModelsPreview, RefreshScope,
    RefreshScopeError, RefreshSummary,
};
pub use credentials::{
    OAuthRefresher, reconcile_home_credential, reconcile_home_credential_with,
    store_vault_credential,
};
pub use error::{ACCOUNT_GONE, AccountWork, AcpError, AcpResult};
pub use harness::{
    AcpChild, ChildEvent, ChildSessionGuard, CloseOutcome, HarnessAccountMetrics, HarnessManager,
    HarnessMetrics, account_home, renew_expiring_antigravity_token,
    renew_expiring_antigravity_token_with_skew, renew_rejected_antigravity_token,
};
pub use model_directory::{Directory, DirectoryModel, Lookup, ModelDirectory};
pub use outbound::{ClientQueue, ClientSink};
pub use pollers::{
    AccountHealth, AnthropicPoller, AnthropicRedeemer, AntigravityPoller, GrokPoller, ListedModels,
    MusePoller, OpenAiPoller, OpenAiRedeemer, PollError, PollResult, PollerLoop, PollerRegistry,
    PostPollHook, QuotaPoller, backfill_emails_from_vault, backfill_plan_tiers_from_vault,
};
pub use probe::{
    MAX_PROBE_MODEL_TRIES, ModelFilter, ProbeModels, probe_account, probe_account_filtered,
    probe_account_with,
};
pub use protocol::{Message, RequestId, RpcError, TurnUsage};
pub use removal::{HomeWork, sweep_ownerless_homes};
pub use router::{
    AcpRouter, ConnCtx, PromptEvent, PromptEvents, ScratchDir, SessionInfo, TurnWishes,
};
pub use signin::{
    SigninEndpoints, SigninKind, SigninManager, SigninProviderStatus, SigninResult, SigninSettings,
    SigninSettingsSource, SigninStart,
};
pub use transport::{
    bridge_io_to_ws, bridge_stdio_to_ws, check_bearer_transport, http_router, run_stdio,
    ws_endpoint,
};

#[cfg(test)]
#[path = "../../test_log.rs"]
mod test_log;
