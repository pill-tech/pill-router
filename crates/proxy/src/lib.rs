//! pill-router HTTP data plane.
//!
//! - `/v1/messages`, `/v1/chat/completions`, `/v1/responses`,
//!   `/v1/responses/compact`, `/v1/alpha/search`, `/v1/images/generations`,
//!   `/v1/models`, `/v1/capabilities`, `/v1/mcp/sound`, `/v1/sound/files/{id}`
//! - custom API provider pool (failover, weighted LB, EWMA latency, lowest cost,
//!   least active, breakers, daily/monthly spend caps)
//! - protocol translation with thinking and family-scoped signature preservation
//! - pre-commit peek failover on empty or SSE-embedded error streams
//! - headerless JSON-vs-SSE sniffing for compaction
//! - SSRF-safe remote image prefetch
//! - opt-in HTTP OAuth executors for Claude Code and Codex only
//!
//! Upstream URL conventions: `openai_*` base URLs include the version path
//! (e.g. `https://api.example.com/v1`, then `/chat/completions`, `/responses`);
//! `anthropic_messages` and `gemini_native` base URLs are the API root
//! (`/v1/messages`, `/v1beta/models/{model}:generateContent` are appended).

pub mod backend;
pub mod cache_diag;
pub mod canonical;
pub mod capabilities;
pub mod diagnostics;
pub mod dialect;
pub mod engine;
pub mod handlers;
pub mod images;
pub mod inflight;
pub mod media;
pub mod oauth;
pub mod pool;
pub mod prefetch;
pub mod report;
pub mod sniff;
pub mod sound;
pub mod speed;
pub mod sse;
pub mod state;
pub mod thinking;

/// Shared upstream HTTP client: never follows redirects (an upstream cannot
/// bounce a request, with its credentials, to another host) and ignores
/// ambient proxy environment variables.
pub fn build_http_client(connect_timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .expect("http client")
}

pub use backend::{CanonicalStream, ExecContext, ExecError, SubscriptionBackend};
pub use cache_diag::{
    CACHE_DIAG_RING_CAP, CacheDiagEntry, CacheDiagLookup, CacheDiagQuery, CacheDiagRing,
};
pub use canonical::{
    CanonMessage, CanonicalRequest, ContentPart, ErrorKind, FileProvider, ImageSource, MediaKind,
    MediaSource, Role, StreamEvent, Usage,
};
pub use capabilities::{Capabilities, capabilities};
pub use handlers::{PRIVATE_HEADER, router};
pub use inflight::{InFlight, RequestEntry, RequestGuard, Transport};
pub use pool::{
    Admission, ApiProviderPool, BreakerState, CreditWarning, CreditWarningKind, ModelBreakerHealth,
    ProviderHealth, SkipReason,
};
pub use prefetch::{ImageFetcher, MediaFetcher, PrefetchError, PrefetchMemo};
pub use report::{
    ModelEntry, ModelHealth, ModelsList, RouteTestReport, models_list, route_test,
    route_test_summary,
};
pub use sniff::{BodyKind, sniff_body};
pub use state::{AccountLock, ProxyDeps, ProxyState};
