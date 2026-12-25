//! `pill-router` server: service assembly, the three independent auth gates,
//! the Admin REST API, the embedded Web Portal, and process lifecycle.

pub mod accounts_cli;
pub mod acp_backend;
pub mod admin;
#[cfg(target_os = "linux")]
mod alloc;
pub mod app;
pub mod auth;
pub mod doctor;
pub mod grants;
pub mod guard;
pub mod handover;
pub mod healthcheck;
pub mod lifecycle;
pub mod panic_hook;
pub mod portal_bootstrap;
pub mod recheck;
pub mod service;
pub mod ui;
pub mod upgrade;
pub mod usage_study;

#[cfg(test)]
#[path = "../../test_log.rs"]
mod test_log;
