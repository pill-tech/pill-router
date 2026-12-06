//! Portal password bootstrap and rotation outside the web portal.
//!
//! - First boot: `PILL_ROUTER_PORTAL_PASSWORD_FILE` (preferred, e.g. a Docker
//!   secret) or `PILL_ROUTER_PORTAL_PASSWORD` seeds the portal password when
//!   none is stored yet. An existing password is never overwritten, and the
//!   password file is only opened while no password is stored (so the secret
//!   can be removed after first boot).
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
use zeroize::Zeroizing;

use crate::auth::hash_password;

/// Initial portal password, read from the environment (exact value).
pub const PORTAL_PASSWORD_ENV: &str = "PILL_ROUTER_PORTAL_PASSWORD";
/// File holding the initial portal password (e.g. `/run/secrets/...`).
pub const PORTAL_PASSWORD_FILE_ENV: &str = "PILL_ROUTER_PORTAL_PASSWORD_FILE";

/// Largest password input accepted from a file or stdin.
const MAX_PASSWORD_BYTES: usize = 4096;

/// Why sign-in is impossible and how to fix it (shared by the startup
/// warning and the login error).
pub const NO_PASSWORD_HINT: &str = "no portal password is set: set PILL_ROUTER_PORTAL_PASSWORD (or PILL_ROUTER_PORTAL_PASSWORD_FILE) and restart, or stop the router and run `pill-router auth set-password --stdin`";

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

/// A requested bootstrap, resolved from the environment only. A password
/// file is not opened until [`apply`] knows no password is stored yet.
pub enum BootstrapSpec {
    /// The exact value of [`PORTAL_PASSWORD_ENV`] (one trailing newline dropped).
    Env(SecretString),
    /// The path in [`PORTAL_PASSWORD_FILE_ENV`].
    File(PathBuf),
}

impl BootstrapSpec {
    pub fn source(&self) -> PasswordSource {
        match self {
            BootstrapSpec::Env(_) => PasswordSource::Env,
            BootstrapSpec::File(p) => PasswordSource::File(p.clone()),
        }
    }
}

impl std::fmt::Debug for BootstrapSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BootstrapSpec::Env(_) => f
                .debug_tuple("Env")
                .field(&pill_router_core::REDACTED)
                .finish(),
            BootstrapSpec::File(p) => f.debug_tuple("File").field(p).finish(),
        }
    }
}

/// What the startup bootstrap did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapOutcome {
    /// Neither variable was set.
    NotRequested,
    /// No password was stored; the supplied one is now the portal password.
    Seeded(PasswordSource),
    /// A password was already stored and was kept (a password file is not read).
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

/// Read at most [`MAX_PASSWORD_BYTES`] bytes of UTF-8 password input. The
/// raw buffer is zeroized on every path, including invalid UTF-8.
fn read_bounded_password(reader: impl Read, what: &str) -> anyhow::Result<SecretString> {
    // Pre-sized so reading never reallocates (and leaves unzeroized copies).
    let mut buf = Zeroizing::new(Vec::with_capacity(MAX_PASSWORD_BYTES + 1));
    reader
        .take(MAX_PASSWORD_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {what}"))?;
    if buf.len() > MAX_PASSWORD_BYTES {
        anyhow::bail!("{what} is longer than {MAX_PASSWORD_BYTES} bytes");
    }
    let text = std::str::from_utf8(&buf).map_err(|_| anyhow::anyhow!("{what} is not UTF-8"))?;
    Ok(SecretString::new(strip_trailing_newline(text)))
}

/// Warn when a password file is readable by group or others.
#[cfg(unix)]
fn warn_if_shared(file: &std::fs::File, path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = file.metadata() {
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{mode:04o}"),
                "password file is readable by group or others; restrict it to the router's user (chmod 600) where possible"
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_shared(_file: &std::fs::File, _path: &Path) {}

/// Read a password from a file (one trailing newline ignored). Warns when the
/// file is group- or world-readable.
pub fn read_password_file(path: &Path) -> anyhow::Result<SecretString> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening password file {}", path.display()))?;
    warn_if_shared(&file, path);
    read_bounded_password(file, &format!("password file {}", path.display()))
}

/// Read a password from a reader such as stdin (one trailing newline ignored).
pub fn read_password_stdin(reader: impl Read) -> anyhow::Result<SecretString> {
    read_bounded_password(reader, "password from stdin")
}

/// Resolve the bootstrap from the environment variables alone (no file is
/// opened). Fails when both variables are set, before anything else runs.
pub fn spec_from_env(
    env: impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<Option<BootstrapSpec>> {
    let value = non_empty(env(PORTAL_PASSWORD_ENV));
    let file = non_empty(env(PORTAL_PASSWORD_FILE_ENV));
    match (value, file) {
        (Some(_), Some(_)) => anyhow::bail!(
            "both {PORTAL_PASSWORD_ENV} and {PORTAL_PASSWORD_FILE_ENV} are set; set only one"
        ),
        (None, None) => Ok(None),
        (Some(v), None) => {
            let v = SecretString::new(
                v.into_string()
                    .map_err(|_| anyhow::anyhow!("{PORTAL_PASSWORD_ENV} is not valid UTF-8"))?,
            );
            Ok(Some(BootstrapSpec::Env(SecretString::new(
                strip_trailing_newline(v.expose()),
            ))))
        }
        (None, Some(path)) => Ok(Some(BootstrapSpec::File(PathBuf::from(path)))),
    }
}

/// Seed the portal password from `spec` when none is stored yet. A stored
/// password is kept without reading the password file, so removing the
/// secret after first boot is safe. A missing/unreadable file or an invalid
/// password (e.g. shorter than 8 characters) is an error only while no
/// password is stored.
pub fn apply(db: &Database, spec: Option<BootstrapSpec>) -> anyhow::Result<BootstrapOutcome> {
    let Some(spec) = spec else {
        return Ok(BootstrapOutcome::NotRequested);
    };
    let source = spec.source();
    if db.portal_password_hash()?.is_some() {
        return Ok(BootstrapOutcome::KeptExisting(source));
    }
    let password = match spec {
        BootstrapSpec::Env(p) => p,
        BootstrapSpec::File(path) => read_password_file(&path)
            .with_context(|| format!("{PORTAL_PASSWORD_FILE_ENV} is set"))?,
    };
    let hash = hash_password(password.expose())
        .with_context(|| format!("initial portal password from {source}"))?;
    db.set_portal_password_hash(Some(&hash))?;
    Ok(BootstrapOutcome::Seeded(source))
}

/// Environment-driven bootstrap: [`spec_from_env`] then [`apply`].
pub fn bootstrap_from_env(
    db: &Database,
    env: impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<BootstrapOutcome> {
    apply(db, spec_from_env(env)?)
}

/// Store a new portal password and end every existing portal session.
/// Returns the new session epoch.
pub fn set_portal_password(db: &Database, password: &str) -> anyhow::Result<i64> {
    let hash = hash_password(password)?;
    Ok(db.set_portal_password_and_bump_epoch(&hash)?)
}

/// Log a bootstrap outcome (never the secret). `has_password` is whether a
/// portal password is stored after the bootstrap ran.
pub fn log_outcome(outcome: &BootstrapOutcome, portal_password_mode: bool, has_password: bool) {
    if portal_password_mode && !has_password {
        tracing::warn!("portal sign-in is locked: {NO_PASSWORD_HINT}");
    }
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
