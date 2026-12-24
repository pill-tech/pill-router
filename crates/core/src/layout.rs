//! On-disk data directory layout.
//!
//! ```text
//! <data_dir>/                 0700
//!   pill-router.lock          exclusive single-writer lock
//!   private/                  0700  vault material, never visible to harnesses
//!     master.key              0600  (only when the keyfile key source is used)
//!     pill-router.db          0600  SQLite (WAL + shm siblings)
//!   homes/                    0700  isolated per-account harness homes
//!     <provider>/<account>/   0700
//! ```
//!
//! Harness processes only ever receive a path under `homes/` (or a scratch
//! directory outside `data_dir` entirely), so a harness that can read its own
//! working tree can never reach the master key or the encrypted database.
//!
//! Older releases kept `master.key` and `pill-router.db` directly in
//! `<data_dir>`. [`DataLayout::prepare`] moves them into `private/` on first
//! start, before the database is opened.

use std::path::{Path, PathBuf};

use crate::error::{CoreError, CoreResult};

pub const PRIVATE_DIR: &str = "private";
pub const HOMES_DIR: &str = "homes";
pub const MASTER_KEY_FILE: &str = "master.key";

/// Resolved, permission-checked data directory layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataLayout {
    pub root: PathBuf,
    pub private: PathBuf,
    pub homes: PathBuf,
}

impl DataLayout {
    /// Paths only, no filesystem access.
    pub fn of(data_dir: &Path) -> Self {
        Self {
            root: data_dir.to_path_buf(),
            private: data_dir.join(PRIVATE_DIR),
            homes: data_dir.join(HOMES_DIR),
        }
    }

    /// Create the layout with `0700` directories and migrate legacy files.
    pub fn prepare(data_dir: &Path) -> CoreResult<Self> {
        let l = Self::of(data_dir);
        for d in [&l.root, &l.private, &l.homes] {
            create_private_dir(d)?;
        }
        l.migrate_legacy()?;
        Ok(l)
    }

    pub fn master_key_path(&self) -> PathBuf {
        self.private.join(MASTER_KEY_FILE)
    }

    pub fn db_path(&self) -> PathBuf {
        self.private.join(crate::storage::DB_FILE)
    }

    fn migrate_legacy(&self) -> CoreResult<()> {
        let db = crate::storage::DB_FILE;
        let legacy_db = self.root.join(db);
        if legacy_db.exists() && !self.db_path().exists() {
            for suffix in ["", "-wal", "-shm"] {
                let from = self.root.join(format!("{db}{suffix}"));
                if from.exists() {
                    std::fs::rename(&from, self.private.join(format!("{db}{suffix}")))?;
                }
            }
        }
        let legacy_key = self.root.join(MASTER_KEY_FILE);
        if legacy_key.exists() {
            if self.master_key_path().exists() {
                return Err(CoreError::Vault(format!(
                    "both {} and {} exist; remove the stale one",
                    legacy_key.display(),
                    self.master_key_path().display()
                )));
            }
            std::fs::rename(&legacy_key, self.master_key_path())?;
        }
        Ok(())
    }
}

/// Create `dir` (and parents) and force mode `0700` on it.
pub fn create_private_dir(dir: &Path) -> CoreResult<()> {
    std::fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)
}

/// Force `mode` on an existing path (no-op on non-unix).
#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> CoreResult<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
pub fn set_mode(_path: &Path, _mode: u32) -> CoreResult<()> {
    Ok(())
}

/// Write `contents` to `path` atomically (temp file + rename) with mode `0600`.
pub fn write_private_file(path: &Path, contents: &[u8]) -> CoreResult<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        if let Err(e) = f.write_all(contents).and_then(|()| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn prepare_creates_private_dirs_and_migrates_legacy_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("pill-router.db"), b"db").unwrap();
        std::fs::write(root.join("pill-router.db-wal"), b"wal").unwrap();
        std::fs::write(root.join("master.key"), b"key").unwrap();
        let l = DataLayout::prepare(&root).unwrap();
        assert_eq!(std::fs::read(l.db_path()).unwrap(), b"db");
        assert_eq!(
            std::fs::read(l.private.join("pill-router.db-wal")).unwrap(),
            b"wal"
        );
        assert_eq!(std::fs::read(l.master_key_path()).unwrap(), b"key");
        assert!(!root.join("pill-router.db").exists());
        assert!(!root.join("master.key").exists());
        #[cfg(unix)]
        for d in [&l.root, &l.private, &l.homes] {
            assert_eq!(mode(d), 0o700, "{}", d.display());
        }
        // Idempotent.
        DataLayout::prepare(&root).unwrap();
    }

    #[test]
    fn private_file_is_0600_and_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cfg.toml");
        write_private_file(&p, b"a").unwrap();
        write_private_file(&p, b"b").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"b");
        #[cfg(unix)]
        assert_eq!(mode(&p), 0o600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
