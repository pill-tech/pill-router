//! The Cloud Code project of an Antigravity account.
//!
//! Google names each Antigravity account's Cloud Code project
//! (`cloudaicompanionProject`) in `/v1internal:loadCodeAssist`, or hands one
//! out through `/v1internal:onboardUser` for an account that was never
//! onboarded (see [`crate::pollers::discover_antigravity_project`]). Callers
//! of a leased token need it, so it is kept durably in two places:
//! - the account's non-secret metadata ([`META_PROJECT_ID`]), which survives
//!   a sign-in made before the account home exists and a re-sign-in with a
//!   new grant (whose token file starts over); and
//! - the account home's `acp_token.json` (`project_id`), merged in with an
//!   atomic owner-only write that keeps every other field.
//!
//! Every token-file write made through [`crate::credentials`] puts the stored
//! project back when the new file lacks one.
//!
//! Discovery is single-flight per account ([`discovery_lock`]): concurrent
//! grants and polls of an account without a project wait for one lookup (and
//! at most one onboarding) instead of each asking Google. Those that queued
//! behind a lookup that found nothing take its answer
//! ([`DiscoveryAttempt`]) rather than repeating it back to back.

use parking_lot::Mutex;
use pill_router_core::Database;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::credentials::credential_writes;
use crate::harness::{ANTIGRAVITY_TOKEN_FILE, antigravity_renew_lock};

/// Account meta key holding an Antigravity account's Cloud Code project.
pub const META_PROJECT_ID: &str = "project_id";

/// Reason of the grant lock on an account Google has no project for. A poll
/// that later finds the project lifts it.
pub const LOCK_REASON_NO_PROJECT: &str = "grant:needs_signin: no Cloud Code project";

/// The reason an account shows when Google has no project for it (a poll
/// marks it `needs_signin`). A later poll that finds the project, even a
/// passive one, lifts that block.
pub const NO_PROJECT_PROBLEM: &str =
    "Google has not set up a project for this account, so it can't be used yet";

/// The last project lookup that ended without a project, kept per account
/// home under its [`discovery_lock`]: a discovery that queued while it ran
/// with the same access token takes its answer instead of asking Google
/// again.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveryAttempt {
    /// When the lookup ended.
    pub(crate) ended: std::time::Instant,
    /// In-memory fingerprint of the access token it used (never the token).
    pub(crate) token: u64,
    pub(crate) lookup: crate::pollers::ProjectLookup,
}

/// Per-account-home lock serializing project discovery (separate from the
/// token renewal lock, which only ever guards short file writes). It guards
/// the home's last unsuccessful attempt.
pub(crate) fn discovery_lock(home: &Path) -> Arc<tokio::sync::Mutex<Option<DiscoveryAttempt>>> {
    type Locks = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<Option<DiscoveryAttempt>>>>>;
    static LOCKS: std::sync::LazyLock<Locks> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    LOCKS.lock().entry(home.to_path_buf()).or_default().clone()
}

/// Token-file keys naming the project, in the order they are read.
const PROJECT_KEYS: &[&str] = &["project_id", "project", "quota_project_id"];

fn clean(p: &str) -> Option<String> {
    let p = p.trim();
    (!p.is_empty()).then(|| p.to_string())
}

fn read_token_file(home: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(home.join(ANTIGRAVITY_TOKEN_FILE)).ok()?;
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(Value::is_object)
}

/// The project named in the account home's `acp_token.json` (the first
/// non-blank of [`PROJECT_KEYS`]).
pub fn token_file_project(home: &Path) -> Option<String> {
    let v = read_token_file(home)?;
    PROJECT_KEYS
        .iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str).and_then(clean))
}

/// The project kept in the account's metadata.
pub fn meta_project(db: &Database, account_id: &str) -> Option<String> {
    db.account_meta(account_id, META_PROJECT_ID)
        .ok()
        .flatten()
        .as_deref()
        .and_then(clean)
}

/// The stored project: the token file's, else the account metadata's.
pub fn stored_project(db: Option<&Database>, home: &Path, account_id: &str) -> Option<String> {
    token_file_project(home).or_else(|| db.and_then(|db| meta_project(db, account_id)))
}

/// Write `project` into the existing `acp_token.json` in `home` (atomically,
/// owner-only, every other field kept). `keep_mtime` restores the file's
/// modification time afterwards, so home/vault reconciliation (which compares
/// it) never mistakes the merge for a harness-rotated credential. A missing
/// or unreadable file is left alone. Returns whether the file changed. Call
/// it inside [`credential_writes`].
pub(crate) fn merge_into_token_file(
    home: &Path,
    project: &str,
    keep_mtime: bool,
) -> std::io::Result<bool> {
    let Some(project) = clean(project) else {
        return Ok(false);
    };
    let path = home.join(ANTIGRAVITY_TOKEN_FILE);
    let Some(mut v) = read_token_file(home) else {
        return Ok(false);
    };
    if v.get("project_id").and_then(Value::as_str).map(str::trim) == Some(project.as_str()) {
        return Ok(false);
    }
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    if let Some(o) = v.as_object_mut() {
        o.insert("project_id".into(), Value::String(project));
    }
    let body = serde_json::to_vec_pretty(&v).map_err(std::io::Error::other)?;
    crate::util::write_private_file(&path, &body)?;
    if let (true, Some(t)) = (keep_mtime, mtime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)?
            .set_modified(t)?;
    }
    Ok(true)
}

/// Put the stored metadata project into a token file that was just written
/// without one (a new grant starts the file over). The caller records the
/// file's new modification time itself.
pub(crate) fn restore_into_token_file(
    db: &Database,
    account_id: &str,
    home: &Path,
) -> std::io::Result<()> {
    if token_file_project(home).is_some() {
        return Ok(());
    }
    match meta_project(db, account_id) {
        Some(p) => merge_into_token_file(home, &p, false).map(|_| ()),
        None => Ok(()),
    }
}

/// Persist a discovered project in the account metadata (when `db` is
/// given) and in `acp_token.json` (when the home has one), under the same
/// per-home lock token renewals take, then in one [`credential_writes`] step.
/// Nothing is written for an account that was removed meanwhile. Only
/// non-secret values are written.
pub async fn persist_project(
    db: Option<&Database>,
    home: &Path,
    account_id: &str,
    project: &str,
) -> std::io::Result<()> {
    let Some(project) = clean(project) else {
        return Ok(());
    };
    let lock = antigravity_renew_lock(home);
    let _guard = lock.lock().await;
    credential_writes(account_id, || {
        if let Some(db) = db {
            let stored = db.get_account(account_id).map_err(std::io::Error::other)?;
            if stored.is_none() {
                return Ok(());
            }
            if meta_project(db, account_id).as_deref() != Some(project.as_str()) {
                db.set_account_meta(account_id, META_PROJECT_ID, &project)
                    .map_err(std::io::Error::other)?;
            }
        }
        if merge_into_token_file(home, &project, true)? {
            tracing::info!(account = %account_id, "recorded the Antigravity Cloud Code project");
        }
        Ok(())
    })
}

/// The stored project, copying a metadata-only one into `acp_token.json`.
pub async fn sync_stored_project(db: &Database, home: &Path, account_id: &str) -> Option<String> {
    if let Some(p) = token_file_project(home) {
        return Some(p);
    }
    let p = meta_project(db, account_id)?;
    if let Err(e) = persist_project(None, home, account_id, &p).await {
        tracing::warn!(account = %account_id, error = %e, "cannot write the Cloud Code project into the token file");
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(home: &Path, v: &Value) {
        let path = home.join(ANTIGRAVITY_TOKEN_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_vec(v).unwrap()).unwrap();
    }

    fn read(home: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(home.join(ANTIGRAVITY_TOKEN_FILE)).unwrap()).unwrap()
    }

    #[test]
    fn token_file_project_reads_every_alias_and_ignores_blanks() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(token_file_project(d.path()), None);
        write(d.path(), &json!({"project_id": "  "}));
        assert_eq!(token_file_project(d.path()), None);
        // A blank `project_id` never hides a named alias.
        write(d.path(), &json!({"project_id": " ", "project": "p-alias"}));
        assert_eq!(token_file_project(d.path()).as_deref(), Some("p-alias"));
        write(d.path(), &json!({"quota_project_id": "q-1"}));
        assert_eq!(token_file_project(d.path()).as_deref(), Some("q-1"));
        write(d.path(), &json!({"project": "p-0", "project_id": " p-1 "}));
        assert_eq!(token_file_project(d.path()).as_deref(), Some("p-1"));
    }

    #[test]
    fn merge_keeps_other_fields_mode_and_mtime() {
        let d = tempfile::tempdir().unwrap();
        // No file: nothing is created.
        assert!(!merge_into_token_file(d.path(), "p-1", true).unwrap());
        assert!(!d.path().join(ANTIGRAVITY_TOKEN_FILE).exists());

        write(
            d.path(),
            &json!({"token": "t", "refresh_token": "r", "x": 1}),
        );
        let path = d.path().join(ANTIGRAVITY_TOKEN_FILE);
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(merge_into_token_file(d.path(), " p-1 ", true).unwrap());
        assert_eq!(
            read(d.path()),
            json!({"token": "t", "refresh_token": "r", "x": 1, "project_id": "p-1"})
        );
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // The same project again: no write.
        assert!(!merge_into_token_file(d.path(), "p-1", true).unwrap());
        // A blank project never clears one.
        assert!(!merge_into_token_file(d.path(), " ", true).unwrap());
        assert_eq!(read(d.path())["project_id"], "p-1");
        // An unreadable file is left alone.
        std::fs::write(&path, "not json").unwrap();
        assert!(!merge_into_token_file(d.path(), "p-2", true).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
    }
}
