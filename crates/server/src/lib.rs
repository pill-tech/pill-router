//! `pill-router` server: service assembly, the three independent auth gates,
//! the Admin REST API, the embedded Web Portal, and process lifecycle.

pub mod acp_backend;
pub mod admin;
pub mod app;
pub mod auth;
pub mod doctor;
pub mod grants;
pub mod guard;
pub mod lifecycle;
pub mod service;
pub mod ui;
