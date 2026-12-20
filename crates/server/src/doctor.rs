//! `pill-router doctor`: read-only environment checks.

use serde::Serialize;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pill_router_core::Database;
use pill_router_core::catalog::DiscoveredModel;
use pill_router_core::harness_offer::check_harness_models;
use pill_router_core::storage::{DataDirLock, LOCK_FILE};
use pill_router_core::vault::KeySource;
use pill_router_core::{CoreError, MasterKey, RouterConfig, SubscriptionProvider};

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    /// Worth a look, but not a failure (`ok` stays true).
    pub warn: bool,
    pub detail: String,
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_string(),
        ok,
        warn: false,
        detail: detail.into(),
    }
}

fn warning(name: &str, detail: impl Into<String>) -> Check {
    Check {
        warn: true,
        ..check(name, true, detail)
    }
}

/// The stored model lists as the doctor found them.
#[derive(Debug)]
enum StoredLists {
    /// No database yet (the router never ran with this data dir).
    Missing,
    /// A database, or a path on the way to it, that could not be looked
    /// at, opened or read. Carries where and why (no contents).
    Unreadable(String),
    Rows(Vec<DiscoveredModel>),
}

fn tiers(n: usize) -> String {
    format!("{n} {}", if n == 1 { "tier" } else { "tiers" })
}

fn accounts(n: usize) -> String {
    format!("{n} {}", if n == 1 { "account" } else { "accounts" })
}

/// Explicit routes asking a subscription pool for a harness model none of
/// its accounts lists (fresh rows only), one warning each. Warn only: the
/// routes keep routing as configured, and every outcome here is `ok`.
/// Tiers whose members have no fresh list are counted as unchecked, since
/// nothing can be concluded about them.
fn harness_model_checks(cfg: &RouterConfig, lists: &StoredLists, now: DateTime<Utc>) -> Vec<Check> {
    const NAME: &str = "harness_models";
    if !cfg.catalog.enabled {
        return vec![check(NAME, true, "not checked: model catalog off")];
    }
    let rows = match lists {
        StoredLists::Missing => {
            return vec![check(NAME, true, "not checked: no model lists yet")];
        }
        StoredLists::Unreadable(cause) => {
            return vec![warning(
                NAME,
                format!("not checked: could not read the stored model lists ({cause})"),
            )];
        }
        StoredLists::Rows(rows) => rows,
    };
    let found = check_harness_models(cfg, rows, now);
    if found.unlisted.is_empty() {
        let detail = match (found.checked, found.unchecked) {
            (0, 0) => "no route sets a harness_model".to_string(),
            (0, u) => format!("not checked: no fresh model list for {}", tiers(u)),
            (c, 0) => format!("no unlisted harness models · {} checked", tiers(c)),
            (c, u) => format!(
                "no unlisted harness models · {} checked · {u} unchecked (no fresh model list)",
                tiers(c)
            ),
        };
        return vec![check(NAME, true, detail)];
    }
    found
        .unlisted
        .iter()
        .map(|u| {
            warning(
                &format!("route:{}", u.model),
                format!(
                    "harness_model `{}` is not listed by any account in the {} pool (tier {}; {} of {} checked)",
                    u.harness_model,
                    u.provider,
                    u.tier + 1,
                    u.checked,
                    accounts(u.members)
                ),
            )
        })
        .collect()
}

/// Why a core call failed, by kind only: never a message that could carry
/// stored contents.
fn error_kind(e: &CoreError) -> String {
    match e {
        CoreError::Io(e) => e.kind().to_string(),
        CoreError::Storage(e) => match e.sqlite_error_code() {
            Some(code) => format!("sqlite {code:?}"),
            None => "storage error".to_string(),
        },
        CoreError::AlreadyRunning(_) => "held by another process".to_string(),
        _ => "unexpected error".to_string(),
    }
}

/// Every stored model list, read without taking the data-dir lock (the
/// router may be running).
fn stored_model_lists(data_dir: &Path) -> StoredLists {
    match Database::open_read_only(data_dir) {
        Ok(None) => StoredLists::Missing,
        Ok(Some(db)) => match db.list_discovered_models() {
            Ok(rows) => StoredLists::Rows(rows),
            Err(e) => {
                let at = db.path().unwrap_or(data_dir).display().to_string();
                StoredLists::Unreadable(format!("{at}: {}", error_kind(&e)))
            }
        },
        Err(e) => {
            StoredLists::Unreadable(format!("under {}: {}", data_dir.display(), error_kind(&e)))
        }
    }
}

/// Whether `path` exists. `NotFound` is "no"; any other failure (for
/// example, permission denied) is an error, never a silent "no".
fn present(path: &Path) -> std::io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The single-writer lock: free, held by a running router (fine), or not
/// usable at all (worth a look: the router would fail the same way).
fn lock_check(data_dir: &Path) -> Check {
    const NAME: &str = "single_writer_lock";
    match DataDirLock::acquire(data_dir) {
        Ok(lock) => {
            drop(lock);
            check(NAME, true, "no other instance is running")
        }
        Err(e @ CoreError::AlreadyRunning(_)) => check(NAME, true, format!("in use: {e}")),
        Err(e) => warning(
            NAME,
            format!(
                "could not open the lockfile {}: {}",
                data_dir.join(LOCK_FILE).display(),
                error_kind(&e)
            ),
        ),
    }
}

/// Where the master key comes from. Reads only an existing key source; an
/// unreadable key path is a warning, never "will be created".
fn vault_check(cfg: &RouterConfig, data_dir: &Path, env_key: Option<String>) -> Check {
    const NAME: &str = "vault_key";
    if let Some(v) = env_key.filter(|v| !v.trim().is_empty()) {
        return match MasterKey::decode(&v) {
            Ok(_) => check(NAME, true, "from PILL_ROUTER_MASTER_KEY"),
            Err(e) => check(NAME, false, e.to_string()),
        };
    }
    let layout = pill_router_core::layout::DataLayout::of(data_dir);
    // Pre-layout location second; moved into `private/` on next start.
    let mut keyfile = None;
    for candidate in [layout.master_key_path(), data_dir.join("master.key")] {
        match present(&candidate) {
            Ok(true) => {
                keyfile = Some(candidate);
                break;
            }
            Ok(false) => {}
            Err(e) => {
                return warning(
                    NAME,
                    format!("could not read {}: {}", candidate.display(), e.kind()),
                );
            }
        }
    }
    if let Some(keyfile) = keyfile {
        return match MasterKey::load(keyfile.parent().unwrap_or(data_dir), None, None) {
            Ok(k) => {
                let src = match k.source() {
                    KeySource::Keyfile(p) => format!("keyfile {}", p.display()),
                    other => format!("{other:?}"),
                };
                check(NAME, true, src)
            }
            Err(e) => check(NAME, false, e.to_string()),
        };
    }
    if cfg.vault.use_keychain {
        check(
            NAME,
            true,
            "OS keychain (created on first start if missing)",
        )
    } else {
        check(
            NAME,
            true,
            "keyfile will be generated (0600) on first start",
        )
    }
}

/// The fixed-width status column of the plain-text report.
pub fn status_label(c: &Check) -> &'static str {
    match (c.ok, c.warn) {
        (false, _) => "FAIL",
        (true, true) => "warn",
        (true, false) => "ok  ",
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    pill_router_core::config::find_on_path(bin, std::env::var_os("PATH").as_deref())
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

    out.push(lock_check(&data_dir));
    let env_key = std::env::var(pill_router_core::vault::MASTER_KEY_ENV).ok();
    out.push(vault_check(&cfg, &data_dir, env_key));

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

    let lists = stored_model_lists(&data_dir);
    out.extend(harness_model_checks(&cfg, &lists, Utc::now()));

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

    const ROUTED: &str = r#"
[[accounts]]
id = "ag-1"
provider = "antigravity"
[[accounts]]
id = "ag-2"
provider = "antigravity"

[[models]]
model = "flash-high"
[[models.tiers]]
target = { kind = "subscription_pool", provider = "antigravity", harness_model = "gemini-9-flash-high" }
"#;

    fn listed(account: &str, model: &str, at: DateTime<Utc>) -> DiscoveredModel {
        DiscoveredModel {
            source_kind: pill_router_core::catalog::DiscoveredSourceKind::Subscription,
            source_id: account.into(),
            origin: Default::default(),
            model_id: model.into(),
            display_name: None,
            image_generation: false,
            efforts: Vec::new(),
            default_effort: None,
            speeds: Vec::new(),
            default_speed: None,
            first_seen_at: at,
            last_seen_at: at,
        }
    }

    fn one_ok(c: &[Check]) -> &str {
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].name, "harness_models");
        assert!(c[0].ok && !c[0].warn, "{c:?}");
        &c[0].detail
    }

    #[test]
    fn harness_model_checks_warn_only_when_a_fresh_list_leaves_it_out() {
        let cfg = RouterConfig::parse(ROUTED).unwrap();
        let now = Utc::now();

        let c = harness_model_checks(&cfg, &StoredLists::Missing, now);
        assert_eq!(one_ok(&c), "not checked: no model lists yet");
        let c = harness_model_checks(
            &cfg,
            &StoredLists::Unreadable("under /data: permission denied".into()),
            now,
        );
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].name, "harness_models");
        assert!(c[0].ok && c[0].warn, "{c:?}");
        assert_eq!(status_label(&c[0]), "warn");
        assert_eq!(
            c[0].detail,
            "not checked: could not read the stored model lists (under /data: permission denied)"
        );

        // Stale lists only: nothing can be concluded.
        let old = now - chrono::Duration::seconds(cfg.catalog.stale_ttl_secs as i64 + 60);
        let rows = StoredLists::Rows(vec![listed("ag-1", "gemini-9-pro", old)]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(one_ok(&c), "not checked: no fresh model list for 1 tier");

        let rows = StoredLists::Rows(vec![listed("ag-1", "gemini-9-pro", now)]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].name, "route:flash-high");
        assert!(c[0].ok && c[0].warn);
        assert_eq!(status_label(&c[0]), "warn");
        assert_eq!(
            c[0].detail,
            "harness_model `gemini-9-flash-high` is not listed by any account in the \
             antigravity pool (tier 1; 1 of 2 accounts checked)"
        );

        // Listed with an effort suffix and another case: offered.
        let rows = StoredLists::Rows(vec![
            listed("ag-1", "gemini-9-pro", now),
            listed("ag-2", "Gemini-9-Flash-Low", now),
        ]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(one_ok(&c), "no unlisted harness models · 1 tier checked");
    }

    #[test]
    fn harness_model_checks_count_unchecked_tiers_and_respect_the_catalog_switch() {
        let two = format!(
            "{ROUTED}
[[models]]
model = \"pro\"
[[models.tiers]]
target = {{ kind = \"subscription_pool\", provider = \"antigravity\", accounts = [\"ag-2\"], harness_model = \"gemini-9-pro\" }}
"
        );
        let mut cfg = RouterConfig::parse(&two).unwrap();
        let now = Utc::now();
        let rows = StoredLists::Rows(vec![listed("ag-1", "gemini-9-flash-high", now)]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(
            one_ok(&c),
            "no unlisted harness models · 1 tier checked · 1 unchecked (no fresh model list)"
        );
        let c = harness_model_checks(&cfg, &StoredLists::Rows(Vec::new()), now);
        assert_eq!(one_ok(&c), "not checked: no fresh model list for 2 tiers");

        // A one-account tier: singular wording.
        let rows = StoredLists::Rows(vec![
            listed("ag-1", "gemini-9-flash-high", now),
            listed("ag-2", "gemini-9-flash-high", now),
        ]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].name, "route:pro");
        assert!(c[0].ok && c[0].warn);
        assert_eq!(
            c[0].detail,
            "harness_model `gemini-9-pro` is not listed by any account in the \
             antigravity pool (tier 1; 1 of 1 account checked)"
        );

        cfg.catalog.enabled = false;
        let rows = StoredLists::Rows(vec![listed("ag-1", "gemini-9-pro", now)]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(one_ok(&c), "not checked: model catalog off");

        let none = RouterConfig::parse("").unwrap();
        let c = harness_model_checks(&none, &StoredLists::Rows(Vec::new()), now);
        assert_eq!(one_ok(&c), "no route sets a harness_model");
    }

    #[test]
    fn an_unreadable_store_is_told_apart_from_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            stored_model_lists(dir.path()),
            StoredLists::Missing
        ));
        std::fs::write(
            dir.path().join(pill_router_core::storage::DB_FILE),
            vec![b'x'; 4096],
        )
        .unwrap();
        match stored_model_lists(dir.path()) {
            StoredLists::Unreadable(cause) => {
                assert!(cause.contains(&dir.path().display().to_string()), "{cause}");
                assert!(cause.contains("NotADatabase"), "{cause}");
                // Kind only: nothing of the file's contents.
                assert!(!cause.contains("xxxx"), "{cause}");
            }
            other => panic!("expected Unreadable, got {other:?}"),
        }
    }

    /// Restores `path` to `mode` on drop, so a failed assert cannot leave
    /// an undeletable temp dir behind.
    #[cfg(unix)]
    struct Mode<'a>(&'a Path, u32);

    #[cfg(unix)]
    impl Mode<'_> {
        fn set(path: &Path, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[cfg(unix)]
    impl Drop for Mode<'_> {
        fn drop(&mut self) {
            Self::set(self.0, self.1);
        }
    }

    /// Root (or CAP_DAC_OVERRIDE) ignores modes: nothing to test there.
    #[cfg(unix)]
    fn ignores_modes(unreadable_dir: &Path) -> bool {
        let ignored = std::fs::read_dir(unreadable_dir).is_ok();
        if ignored {
            eprintln!("skipped: running with permission overrides (root)");
        }
        ignored
    }

    fn no_keyfile_cfg() -> RouterConfig {
        let mut cfg = RouterConfig::default();
        cfg.vault.use_keychain = false;
        cfg
    }

    #[test]
    fn vault_check_reports_each_key_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = no_keyfile_cfg();
        let c = vault_check(&cfg, dir.path(), None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "keyfile will be generated (0600) on first start");
        cfg.vault.use_keychain = true;
        let c = vault_check(&cfg, dir.path(), Some("  ".into()));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "OS keychain (created on first start if missing)");

        let c = vault_check(&cfg, dir.path(), Some("not a key".into()));
        assert!(!c.ok, "{c:?}");

        // A keyfile in `private/` wins over the keychain.
        drop(Database::open(dir.path()).unwrap());
        let key = MasterKey::load(&dir.path().join("private"), None, None).unwrap();
        let c = vault_check(&cfg, dir.path(), None);
        assert!(c.ok && !c.warn, "{c:?}");
        let KeySource::Keyfile(path) = key.source() else {
            panic!("{:?}", key.source())
        };
        assert_eq!(c.detail, format!("keyfile {}", path.display()));
    }

    /// An unreadable `private/` is a warning naming the path and the
    /// cause, never "will be generated" or "created on first start".
    #[cfg(unix)]
    #[test]
    fn vault_check_warns_when_private_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        drop(Database::open(dir.path()).unwrap());
        let private = dir.path().join("private");
        let mut cfg = no_keyfile_cfg();
        let (plain, keychain, skipped) = {
            let _restore = Mode(&private, 0o700);
            Mode::set(&private, 0o000);
            let skipped = ignores_modes(&private);
            let plain = vault_check(&cfg, dir.path(), None);
            cfg.vault.use_keychain = true;
            let keychain = vault_check(&cfg, dir.path(), None);
            (plain, keychain, skipped)
        };
        if skipped {
            return;
        }
        let want = format!(
            "could not read {}: permission denied",
            private.join("master.key").display()
        );
        for c in [&plain, &keychain] {
            assert!(c.ok && c.warn, "{c:?}");
            assert_eq!(status_label(c), "warn");
            assert_eq!(c.detail, want);
        }
        eprintln!(
            "checked: vault_key {} · {}",
            status_label(&plain),
            plain.detail
        );
        // Readable again: the plain answer is back.
        cfg.vault.use_keychain = false;
        let c = vault_check(&cfg, dir.path(), None);
        assert!(c.ok && !c.warn, "{c:?}");
    }

    #[test]
    fn lock_check_tells_a_running_router_apart() {
        let dir = tempfile::tempdir().unwrap();
        let c = lock_check(dir.path());
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "no other instance is running");

        let held = DataDirLock::acquire(dir.path()).unwrap();
        let c = lock_check(dir.path());
        assert!(c.ok && !c.warn, "{c:?}");
        assert!(c.detail.starts_with("in use: "), "{}", c.detail);
        assert!(c.detail.contains(LOCK_FILE), "{}", c.detail);
        drop(held);
    }

    /// A lockfile that cannot be opened is a warning, not "in use".
    #[cfg(unix)]
    #[test]
    fn lock_check_warns_when_the_lockfile_cannot_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        drop(DataDirLock::acquire(dir.path()).unwrap());
        let lockfile = dir.path().join(LOCK_FILE);
        let (c, skipped) = {
            let _restore = Mode(&lockfile, 0o600);
            Mode::set(&lockfile, 0o000);
            // A mode-0 file opens only with permission overrides.
            let skipped = std::fs::File::open(&lockfile).is_ok();
            if skipped {
                eprintln!("skipped: running with permission overrides (root)");
            }
            (lock_check(dir.path()), skipped)
        };
        if skipped {
            return;
        }
        assert!(c.ok && c.warn, "{c:?}");
        assert_eq!(status_label(&c), "warn");
        assert_eq!(
            c.detail,
            format!(
                "could not open the lockfile {}: permission denied",
                lockfile.display()
            )
        );
        eprintln!(
            "checked: single_writer_lock {} · {}",
            status_label(&c),
            c.detail
        );
        // Usable again: free.
        assert_eq!(
            lock_check(dir.path()).detail,
            "no other instance is running"
        );
    }

    /// An unreadable `private/` makes the stored lists unreadable (with
    /// where and why), and the harness check a warning.
    #[cfg(unix)]
    #[test]
    fn stored_lists_under_an_unreadable_private_dir_warn() {
        let dir = tempfile::tempdir().unwrap();
        drop(Database::open(dir.path()).unwrap());
        let private = dir.path().join("private");
        let (lists, skipped) = {
            let _restore = Mode(&private, 0o700);
            Mode::set(&private, 0o000);
            (stored_model_lists(dir.path()), ignores_modes(&private))
        };
        if skipped {
            return;
        }
        let cause = match &lists {
            StoredLists::Unreadable(cause) => cause.clone(),
            other => panic!("expected Unreadable, got {other:?}"),
        };
        assert_eq!(
            cause,
            format!("under {}: permission denied", dir.path().display())
        );
        let cfg = RouterConfig::parse(ROUTED).unwrap();
        let c = harness_model_checks(&cfg, &lists, Utc::now());
        assert_eq!(c.len(), 1, "{c:?}");
        assert!(c[0].ok && c[0].warn, "{c:?}");
        eprintln!(
            "checked: harness_models {} · {}",
            status_label(&c[0]),
            c[0].detail
        );
        // Readable again: no lists yet, but readable.
        assert!(matches!(
            stored_model_lists(dir.path()),
            StoredLists::Rows(_)
        ));
    }

    #[test]
    fn doctor_reads_stored_lists_beside_a_running_router_and_still_passes() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cfg_path = dir.path().join("c.toml");
        std::fs::write(
            &cfg_path,
            format!(
                "[server]\ndata_dir = {:?}\n{ROUTED}",
                data.display().to_string()
            ),
        )
        .unwrap();
        // Before the router ever ran: no lists to read.
        let checks = run(Some(&cfg_path));
        assert!(
            checks
                .iter()
                .any(|c| c.name == "harness_models" && c.ok && !c.warn),
            "{checks:?}"
        );

        // The "running router" holds the lock and has stored a list.
        let db = Database::open(&data).unwrap();
        db.upsert_discovered_models(&[listed("ag-2", "gemini-9-pro", Utc::now())])
            .unwrap();
        let checks = run(Some(&cfg_path));
        let w = checks
            .iter()
            .find(|c| c.name == "route:flash-high")
            .unwrap_or_else(|| panic!("{checks:?}"));
        assert!(w.ok && w.warn);
        assert!(w.detail.contains("gemini-9-flash-high"), "{}", w.detail);
        assert!(w.detail.contains("antigravity"), "{}", w.detail);
        // Read only: the stored rows are untouched.
        assert_eq!(db.list_discovered_models().unwrap().len(), 1);

        let json = serde_json::to_value(w).unwrap();
        assert_eq!(json["warn"], true);
        assert_eq!(json["ok"], true);
    }
}
