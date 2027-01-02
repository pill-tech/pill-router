//! pill-router core: configuration, storage, vault, quota graph, routing and signatures.
//!
//! Everything protocol- or transport-specific lives in the other crates; this
//! crate holds the domain model they share.

pub mod account_health;
pub mod caller;
pub mod catalog;
pub mod clock;
pub mod config;
pub mod credentials;
pub mod error;
pub mod events;
pub mod grants;
pub mod grok;
pub mod harness_offer;
pub mod layout;
pub mod login_end;
pub mod modality;
pub mod model_sources;
pub mod netguard;
pub mod panics;
pub mod pricing;
pub mod provider;
pub mod quota;
pub mod routing;
pub mod secret;
pub mod shutdown;
pub mod signatures;
pub mod storage;
pub mod team_estimate;
pub mod times;
pub mod usage;
pub mod usage_study;
pub mod vault;

pub use caller::{ClientFamily, ErrorCaller, classify_client};
pub use clock::{Clock, ManualClock, SharedClock, SystemClock, system_clock};
pub use config::{AccountConfig, ApiProviderConfig, ConfigStore, RouterConfig};
pub use credentials::{CallerIdentity, CallerPolicy, CredentialRefresher, OAuthCredential};
pub use error::{CoreError, CoreResult};
pub use modality::{Modality, ModalitySet};
pub use netguard::{Destination, OutboundClient, Refusal};
pub use provider::{ApiDialect, ModelFamily, SubscriptionProvider};
pub use routing::META_ORG_REF;
pub use secret::{REDACTED, SecretString};
pub use storage::Database;
pub use vault::{DiagnosticHasher, MasterKey, SecretKind, Vault};

#[cfg(test)]
#[path = "../../test_log.rs"]
mod test_log;
