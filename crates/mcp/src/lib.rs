//! pill-router hosted MCP server (`/mcp`), stdio bridge, and the shared
//! [`control::ControlPlane`] service used by both MCP and the Admin API.

pub mod bridge;
pub mod control;
pub mod protocol;
pub mod redact;
pub mod server;
pub mod tools;

pub use bridge::StdioBridge;
pub use control::{ControlError, ControlPlane};
pub use server::{McpCaller, McpServer};

#[cfg(test)]
#[path = "../../test_log.rs"]
mod test_log;
