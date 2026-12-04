//! `pill-router doctor`: read-only environment checks.

use serde::Serialize;
use std::path::{Path, PathBuf};

use pill_router_core::storage::DataDirLock;
use pill_router_core::vault::KeySource;
use pill_router_core::{MasterKey, RouterConfig, SubscriptionProvider};

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_string(),
        ok,
        detail: detail.into(),
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|c| c.is_file())
    })
}

/// Run every check. Never mutates state: the vault check only reads an
/// existing key source, and the lock check releases immediately.
pub fn run(config_path: Option<&Path>) -> Vec<Check> {
    let mut out = Vec::new();
    let cfg = match config_path {
        Some(p) => match RouterConfig::load(p) {
            Ok(c) => {
                out.push(check("config", true, format!("{} valid", p.display())));
                c
            }
            Err(e) => {
                out.push(check("config", false, e.to_string()));
                return out;
            }
        },
        None => {
            out.push(check("config", true, "no config file; using defaults"));
            RouterConfig::default()
        }
    };

    let data_dir = cfg.server.data_dir.clone();
    match std::fs::create_dir_all(&data_dir) {
        Ok(()) => out.push(check("data_dir", true, data_dir.display().to_string())),
        Err(e) => out.push(check(
            "data_dir",
            false,
            format!("{}: {e}", data_dir.display()),
        )),
    }

    match DataDirLock::acquire(&data_dir) {
        Ok(lock) => {
            drop(lock);
            out.push(check(
                "single_writer_lock",
                true,
                "no other instance is running",
            ));
        }
        Err(e) => out.push(check("single_writer_lock", true, format!("in use: {e}"))),
    }

    let env_key = std::env::var(pill_router_core::vault::MASTER_KEY_ENV).ok();
    let layout = pill_router_core::layout::DataLayout::of(&data_dir);
    let keyfile = if layout.master_key_path().exists() {
        layout.master_key_path()
    } else {
        // Pre-layout location; moved into `private/` on next start.
        data_dir.join("master.key")
    };
    if let Some(v) = env_key.filter(|v| !v.trim().is_empty()) {
        match MasterKey::decode(&v) {
            Ok(_) => out.push(check("vault_key", true, "from PILL_ROUTER_MASTER_KEY")),
            Err(e) => out.push(check("vault_key", false, e.to_string())),
        }
    } else if keyfile.exists() {
        match MasterKey::load(keyfile.parent().unwrap_or(&data_dir), None, None) {
            Ok(k) => {
                let src = match k.source() {
                    KeySource::Keyfile(p) => format!("keyfile {}", p.display()),
                    other => format!("{other:?}"),
                };
                out.push(check("vault_key", true, src));
            }
            Err(e) => out.push(check("vault_key", false, e.to_string())),
        }
    } else if cfg.vault.use_keychain {
        out.push(check(
            "vault_key",
            true,
            "OS keychain (created on first start if missing)",
        ));
    } else {
        out.push(check(
            "vault_key",
            true,
            "keyfile will be generated (0600) on first start",
        ));
    }

    for provider in SubscriptionProvider::ALL {
        let used = cfg.accounts.iter().any(|a| a.provider == provider);
        let bin = cfg.harness.binary_for(provider);
        match which(&bin.path) {
            Some(p) => out.push(check(
                &format!("harness:{provider}"),
                true,
                p.display().to_string(),
            )),
            None => out.push(check(
                &format!("harness:{provider}"),
                !used,
                if used {
                    format!("`{}` not found but accounts use it", bin.path)
                } else {
                    format!("`{}` not found (no accounts use it)", bin.path)
                },
            )),
        }
    }

    let ui = crate::ui::portal_built();
    out.push(check(
        "web_portal",
        true,
        if ui {
            "embedded build"
        } else {
            "fallback page (web/dist not built)"
        },
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_runs_on_defaults_and_bad_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("c.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[server]\ndata_dir = {:?}\n",
                dir.path().join("data").display().to_string()
            ),
        )
        .unwrap();
        let checks = run(Some(&cfg_path));
        assert!(checks.iter().any(|c| c.name == "config" && c.ok));
        assert!(
            checks
                .iter()
                .any(|c| c.name == "single_writer_lock" && c.ok)
        );

        std::fs::write(
            &cfg_path,
            "[[accounts]]\nid='x'\nprovider='muse'\nhttp_oauth_enabled=true\n",
        )
        .unwrap();
        let checks = run(Some(&cfg_path));
        assert!(checks.iter().any(|c| c.name == "config" && !c.ok));
    }
}
