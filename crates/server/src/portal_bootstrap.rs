//! Portal password bootstrap and rotation outside the web portal.
//!
//! - First boot: `PILL_ROUTER_PORTAL_PASSWORD_FILE` (preferred, e.g. a Docker
//!   secret) or `PILL_ROUTER_PORTAL_PASSWORD` seeds the portal password when
//!   none is stored yet. An existing password is never overwritten.
//! - Rotation: `pill-router auth set-password --stdin | --password-file <path>`
//!   stores a new password and ends every existing portal session.
//!
//! In every input path a single trailing `\n` or `\r\n` is ignored (so
//! `echo pw > file` and `printf 'pw\n' | ... --stdin` work); every other
//! character, including leading or trailing spaces, is part of the password.
//! The password and its hash are never logged or printed.

use anyhow::Context;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use pill_router_core::{Database, SecretString};

use crate::auth::hash_password;

/// Initial portal password, read from the environment (exact value).
pub const PORTAL_PASSWORD_ENV: &str = "PILL_ROUTER_PORTAL_PASSWORD";
/// File holding the initial portal password (e.g. `/run/secrets/...`).
pub const PORTAL_PASSWORD_FILE_ENV: &str = "PILL_ROUTER_PORTAL_PASSWORD_FILE";

/// Largest password input accepted from a file or stdin.
const MAX_PASSWORD_INPUT: u64 = 4096;

/// Where a bootstrap password came from (never the password itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordSource {
    Env,
    File(PathBuf),
}

impl std::fmt::Display for PasswordSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasswordSource::Env => write!(f, "{PORTAL_PASSWORD_ENV}"),
            PasswordSource::File(p) => {
                write!(f, "{PORTAL_PASSWORD_FILE_ENV} ({})", p.display())
            }
        }
    }
}

/// A requested bootstrap: the source and the password it supplied.
pub struct BootstrapRequest {
    pub source: PasswordSource,
    password: SecretString,
}

impl std::fmt::Debug for BootstrapRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BootstrapRequest")
            .field("source", &self.source)
            .field("password", &pill_router_core::REDACTED)
            .finish()
    }
}

/// What the startup bootstrap did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapOutcome {
    /// Neither variable was set.
    NotRequested,
    /// No password was stored; the supplied one is now the portal password.
    Seeded(PasswordSource),
    /// A password was already stored and was kept.
    KeptExisting(PasswordSource),
}

/// Drop one trailing `\r\n` or `\n`.
pub fn strip_trailing_newline(s: &str) -> &str {
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

fn non_empty(v: Option<OsString>) -> Option<OsString> {
    v.filter(|v| !v.is_empty())
}

/// Read at most [`MAX_PASSWORD_INPUT`] bytes of UTF-8 password input.
fn read_limited(reader: impl Read, what: &str) -> anyhow::Result<SecretString> {
    let mut buf = Vec::new();
    reader
        .take(MAX_PASSWORD_INPUT + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {what}"))?;
    if buf.len() as u64 > MAX_PASSWORD_INPUT {
        anyhow::bail!("{what} is longer than {MAX_PASSWORD_INPUT} bytes");
    }
    let text = String::from_utf8(buf).map_err(|_| anyhow::anyhow!("{what} is not UTF-8"))?;
    let text = SecretString::new(text);
    Ok(SecretString::new(strip_trailing_newline(text.expose())))
}

/// Read a password from a file (one trailing newline ignored).
pub fn read_password_file(path: &Path) -> anyhow::Result<SecretString> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening password file {}", path.display()))?;
    read_limited(file, &format!("password file {}", path.display()))
}

/// Read a password from a reader such as stdin (one trailing newline ignored).
pub fn read_password_stdin(reader: impl Read) -> anyhow::Result<SecretString> {
    read_limited(reader, "password from stdin")
}

/// Resolve the bootstrap request from the environment. Fails when both
/// variables are set, or when the password file cannot be read.
pub fn request_from_env(
    env: impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<Option<BootstrapRequest>> {
    let value = non_empty(env(PORTAL_PASSWORD_ENV));
    let file = non_empty(env(PORTAL_PASSWORD_FILE_ENV));
    match (value, file) {
        (Some(_), Some(_)) => anyhow::bail!(
            "both {PORTAL_PASSWORD_ENV} and {PORTAL_PASSWORD_FILE_ENV} are set; set only one"
        ),
        (None, None) => Ok(None),
        (Some(v), None) => {
            let v = v
                .into_string()
                .map_err(|_| anyhow::anyhow!("{PORTAL_PASSWORD_ENV} is not valid UTF-8"))?;
            let v = SecretString::new(v);
            Ok(Some(BootstrapRequest {
                source: PasswordSource::Env,
                password: SecretString::new(strip_trailing_newline(v.expose())),
            }))
        }
        (None, Some(path)) => {
            let path = PathBuf::from(path);
            let password = read_password_file(&path)
                .with_context(|| format!("{PORTAL_PASSWORD_FILE_ENV} is set"))?;
            Ok(Some(BootstrapRequest {
                source: PasswordSource::File(path),
                password,
            }))
        }
    }
}

/// Seed the portal password from `request` when none is stored yet. An
/// invalid password (e.g. shorter than 8 characters) is an error.
pub fn apply(db: &Database, request: Option<BootstrapRequest>) -> anyhow::Result<BootstrapOutcome> {
    let Some(request) = request else {
        return Ok(BootstrapOutcome::NotRequested);
    };
    if db.portal_password_hash()?.is_some() {
        return Ok(BootstrapOutcome::KeptExisting(request.source));
    }
    let hash = hash_password(request.password.expose())
        .with_context(|| format!("initial portal password from {}", request.source))?;
    db.set_portal_password_hash(Some(&hash))?;
    Ok(BootstrapOutcome::Seeded(request.source))
}

/// Environment-driven bootstrap: [`request_from_env`] then [`apply`].
pub fn bootstrap_from_env(
    db: &Database,
    env: impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<BootstrapOutcome> {
    apply(db, request_from_env(env)?)
}

/// Store a new portal password and end every existing portal session.
/// Returns the new session epoch.
pub fn set_portal_password(db: &Database, password: &str) -> anyhow::Result<i64> {
    let hash = hash_password(password)?;
    db.set_portal_password_hash(Some(&hash))?;
    Ok(db.bump_portal_session_epoch()?)
}

/// Log a bootstrap outcome (never the secret).
pub fn log_outcome(outcome: &BootstrapOutcome, portal_password_mode: bool) {
    match outcome {
        BootstrapOutcome::NotRequested => {}
        BootstrapOutcome::Seeded(source) => {
            tracing::info!(
                source = %source,
                "initial portal password seeded; you may remove the variable (and file) after first boot"
            );
            if !portal_password_mode {
                tracing::warn!(
                    "auth.portal is not \"password\"; the seeded password takes effect once portal sign-in is enabled"
                );
            }
        }
        BootstrapOutcome::KeptExisting(source) => tracing::warn!(
            source = %source,
            "a portal password is already set and was kept; unset the bootstrap variable, and rotate the password with `pill-router auth set-password` or in the portal"
        ),
    }
}
