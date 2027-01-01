//! `pill-router doctor`: read-only environment checks.

use serde::Serialize;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pill_router_core::Database;
use pill_router_core::catalog::DiscoveredModel;
use pill_router_core::harness_offer::check_harness_models;
use pill_router_core::layout::MASTER_KEY_FILE;
use pill_router_core::storage::{DataDirLock, LOCK_FILE};
use pill_router_core::vault::{
    CANARY_FILE, KEYCHAIN_SERVICE, KeychainHook, KeychainLookup, SystemKeychain,
};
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
/// Tiers whose members have no fresh list are counted as unchecked, and
/// tiers asking for a harness model no list can ever hold (a Claude Code
/// alias such as `opus`) are counted apart as aliases: nothing can be
/// concluded about either.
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
        let mut parts = match (found.checked, found.unchecked) {
            (0, 0) => Vec::new(),
            (0, u) => vec![format!("not checked: no fresh model list for {}", tiers(u))],
            (c, 0) => vec![format!("no unlisted harness models · {} checked", tiers(c))],
            (c, u) => vec![format!(
                "no unlisted harness models · {} checked · {u} unchecked (no fresh model list)",
                tiers(c)
            )],
        };
        if found.aliases > 0 {
            let a = found.aliases;
            let token = format!(
                "{a} {} (not listable)",
                if a == 1 { "alias" } else { "aliases" }
            );
            parts.push(if parts.is_empty() {
                format!("not checked: {token}")
            } else {
                token
            });
        }
        let detail = if parts.is_empty() {
            "no route sets a harness_model".to_string()
        } else {
            parts.join(" · ")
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
                "could not use the lockfile {}: {}",
                data_dir.join(LOCK_FILE).display(),
                error_kind(&e)
            ),
        ),
    }
}

/// A keyfile path as the doctor found it. Looked at and read only: no
/// path here is ever created or written.
#[derive(Debug, PartialEq)]
enum Keyfile {
    Missing,
    /// A symlink whose target is gone.
    Dangling,
    /// Present, `0600` (unix) and decodes to a 32-byte key.
    Valid,
    /// Present but the router would refuse it (not UTF-8 text, a
    /// directory, mode or encoding). Carries the path and why, never the
    /// contents.
    Invalid(String),
    /// Could not be looked at or read (e.g. permission denied). Carries the
    /// path and the error kind.
    Unreadable(String),
}

/// What a keyfile path that `open` did not find is, given its
/// `symlink_metadata` taken just after. Only a symlink is `Dangling`: a
/// regular file there now was put there after the `open` (e.g. a starting
/// router moving the legacy keyfile into `private/`), so the path is
/// `Missing` and the next look finds the file.
fn not_found(meta: std::io::Result<std::fs::Metadata>) -> Keyfile {
    match meta {
        Ok(m) if m.file_type().is_symlink() => Keyfile::Dangling,
        _ => Keyfile::Missing,
    }
}

fn unreadable(path: &Path, e: &std::io::Error) -> Keyfile {
    Keyfile::Unreadable(format!("could not read {}: {}", path.display(), e.kind()))
}

/// Read and decode the keyfile at `path` with no create path: a file that
/// is gone by the time it is read (e.g. a starting router just moved it)
/// is `Missing`, never replaced. Mirrors the router's checks on an
/// existing keyfile (UTF-8 text, `0600`, 32 bytes as base64 or hex). The
/// file is opened once, so its mode is that of the file read.
fn probe_keyfile(path: &Path) -> Keyfile {
    use std::io::{ErrorKind, Read};
    // What the router's `read_to_string` refuses for the content, whoever
    // runs it: a fail, not "could not read".
    let refused =
        |e: &std::io::Error| Keyfile::Invalid(format!("keyfile {}: {}", path.display(), e.kind()));
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        // A dangling symlink, or no entry at all.
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return not_found(std::fs::symlink_metadata(path));
        }
        Err(e) if e.kind() == ErrorKind::IsADirectory => return refused(&e),
        Err(e) => return unreadable(path, &e),
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(e) => return unreadable(path, &e),
    };
    // Sized up front so the buffer is not regrown (and copied) while read.
    let cap = usize::try_from(meta.len()).unwrap_or(0).min(64 * 1024) + 1;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(cap));
    match file.read_to_end(&mut bytes) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::IsADirectory => return refused(&e),
        Err(e) => return unreadable(path, &e),
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Keyfile::Invalid(format!("keyfile {}: not UTF-8 text", path.display()));
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Keyfile::Invalid(format!(
                "keyfile {} must be 0600 (found {mode:o})",
                path.display()
            ));
        }
    }
    match MasterKey::decode(text).map(zeroize::Zeroizing::new) {
        Ok(_) => Keyfile::Valid,
        Err(e) => Keyfile::Invalid(format!("keyfile {}: {e}", path.display())),
    }
}

/// Why a key the router would generate cannot be used: the data directory
/// already has a canary sealed with another key, so `verify_canary` would
/// refuse it at startup and the new key would be left behind. `fix` says
/// what to do instead.
fn new_key_refused(canary: &Path, fix: &str) -> String {
    format!(
        "{} exists: a new key would not open this data directory; {fix}",
        canary.display()
    )
}

const RESTORE_KEY: &str = "restore the original master key";

/// Where the master key comes from, in the router's order
/// (`MasterKey::load`): `PILL_ROUTER_MASTER_KEY`, then the OS keychain when
/// `keychain` is given (`vault.use_keychain`), then the keyfile. Reads only:
/// nothing is created in the keychain or on disk, and no key material
/// reaches the detail. An unreadable key path is a warning, never "will be
/// generated".
///
/// Before any key source, as at startup (`Database::open` moves the legacy
/// keyfile into `private/` before the key is loaded): both keyfiles present
/// fails whatever the key source. A key that would be generated (no keyfile,
/// or no keychain item) fails when `private/vault.canary` exists.
fn vault_check(
    data_dir: &Path,
    env_key: Option<String>,
    keychain: Option<&dyn KeychainHook>,
) -> Check {
    const NAME: &str = "vault_key";
    let env_key = env_key.map(zeroize::Zeroizing::new);
    let layout = pill_router_core::layout::DataLayout::of(data_dir);
    let private = layout.master_key_path();
    // Pre-layout location; moved into `private/` on next start.
    let legacy = data_dir.join(MASTER_KEY_FILE);
    // `DataLayout::migrate_legacy` refuses both, with these words and the
    // same `exists` test, before any key source is looked at. `private`
    // first: a starting router's legacy → private rename landing between
    // the two looks then cannot pass for both.
    if private.exists() && legacy.exists() {
        let refused = CoreError::Vault(format!(
            "both {} and {} exist; remove the stale one",
            legacy.display(),
            private.display()
        ));
        return check(NAME, false, refused.to_string());
    }
    let canary = layout.private.join(CANARY_FILE);
    let has_canary = || std::fs::symlink_metadata(&canary).is_ok();
    if let Some(v) = env_key.as_ref().filter(|v| !v.trim().is_empty()) {
        return match MasterKey::decode(v).map(zeroize::Zeroizing::new) {
            Ok(_) => check(NAME, true, "from PILL_ROUTER_MASTER_KEY"),
            Err(e) => check(NAME, false, e.to_string()),
        };
    }
    if let Some(kc) = keychain {
        // A keyfile is never read in keychain mode: mention it, nothing more.
        let stray = [&private, &legacy]
            .into_iter()
            .find(|p| std::fs::symlink_metadata(p).is_ok());
        let (ok, mut detail) = match kc.get(KEYCHAIN_SERVICE) {
            Ok(KeychainLookup::Found(v)) => {
                let v = zeroize::Zeroizing::new(v);
                match MasterKey::decode(&v).map(zeroize::Zeroizing::new) {
                    Ok(_) => (true, "OS keychain".to_string()),
                    Err(e) => return check(NAME, false, format!("OS keychain: {e}")),
                }
            }
            Ok(KeychainLookup::NotFound) if has_canary() => {
                // With a keyfile there (typically `use_keychain` turned on
                // for a keyfile install), that keyfile is the original key.
                let fix = if stray.is_some() {
                    "turn vault.use_keychain off, or put the unused keyfile's key in the keychain"
                } else {
                    RESTORE_KEY
                };
                (
                    false,
                    format!(
                        "OS keychain has no key, and {}",
                        new_key_refused(&canary, fix)
                    ),
                )
            }
            Ok(KeychainLookup::NotFound) => (
                true,
                "OS keychain (no key yet; created on first start)".to_string(),
            ),
            // The router fails closed on these too.
            Err(e) => return check(NAME, false, format!("OS keychain: {e}")),
        };
        if let Some(stray) = stray {
            detail.push_str(&format!(" · keyfile {} is not used", stray.display()));
        }
        return check(NAME, ok, detail);
    }
    let mut at = &private;
    let mut found = probe_keyfile(at);
    if found == Keyfile::Missing {
        at = &legacy;
        found = probe_keyfile(at);
        if found == Keyfile::Missing {
            // A router starting between the two looks moves the legacy
            // file into `private/`: look there once more.
            at = &private;
            found = probe_keyfile(at);
        }
    }
    if found == Keyfile::Missing && has_canary() {
        // A starting router writes its new keyfile before the canary: one
        // more look, so that race is not taken for a lost key.
        found = probe_keyfile(at);
        if found == Keyfile::Missing {
            return check(
                NAME,
                false,
                format!("no keyfile, and {}", new_key_refused(&canary, RESTORE_KEY)),
            );
        }
    }
    match found {
        Keyfile::Missing => check(
            NAME,
            true,
            "keyfile will be generated (0600) on first start",
        ),
        Keyfile::Valid if at == &legacy => check(
            NAME,
            true,
            format!(
                "keyfile {} (moved into private/ on next start)",
                at.display()
            ),
        ),
        Keyfile::Valid => check(NAME, true, format!("keyfile {}", at.display())),
        Keyfile::Dangling => warning(
            NAME,
            format!("{} is a symlink to a missing file", at.display()),
        ),
        Keyfile::Unreadable(detail) => warning(NAME, detail),
        Keyfile::Invalid(detail) => check(NAME, false, detail),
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
    let system_keychain = SystemKeychain;
    let keychain = cfg
        .vault
        .use_keychain
        .then_some(&system_keychain as &dyn KeychainHook);
    out.push(vault_check(&data_dir, env_key, keychain));

    for provider in SubscriptionProvider::ALL {
        // Only enabled accounts start a harness: a disabled one with a
        // missing binary fails nothing (nor a hot swap's preflight).
        let used = cfg
            .accounts
            .iter()
            .any(|a| a.provider == provider && a.enabled);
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
                    format!("`{}` not found but enabled accounts use it", bin.path)
                } else {
                    format!("`{}` not found (no enabled accounts use it)", bin.path)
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
    use pill_router_core::CoreResult;
    use pill_router_core::vault::KeySource;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    /// A disabled account starts no harness, so its missing binary fails
    /// nothing (it would otherwise block every hot swap's preflight).
    #[test]
    fn a_disabled_account_with_a_missing_harness_fails_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("c.toml");
        let write = |enabled: bool| {
            std::fs::write(
                &cfg_path,
                format!(
                    "[server]\ndata_dir = {:?}\n[harness.binaries.codex]\npath = \"/nonexistent/pill-router-test-codex\"\n[[accounts]]\nid = \"c\"\nprovider = \"codex\"\nenabled = {enabled}\n",
                    dir.path().join("data").display().to_string()
                ),
            )
            .unwrap();
        };
        fn harness(checks: &[Check]) -> &Check {
            checks
                .iter()
                .find(|c| c.detail.contains("pill-router-test-codex"))
                .unwrap()
        }
        write(false);
        let checks = run(Some(&cfg_path));
        assert!(checks.iter().any(|c| c.name == "config" && c.ok));
        let c = harness(&checks);
        assert!(c.ok, "{c:?}");
        assert!(c.detail.contains("no enabled accounts"), "{c:?}");
        write(true);
        let checks = run(Some(&cfg_path));
        let c = harness(&checks);
        assert!(!c.ok, "{c:?}");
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
            context_window: None,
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
    fn harness_model_checks_count_claude_code_aliases_apart_from_unchecked_tiers() {
        let alias = |n: usize| {
            let mut t = String::from("[[accounts]]\nid = \"cc-1\"\nprovider = \"claude_code\"\n");
            for (i, name) in ["opus", "sonnet"].iter().take(n).enumerate() {
                t += &format!(
                    "[[models]]\nmodel = \"cc-{i}\"\n[[models.tiers]]\n\
                     target = {{ kind = \"subscription_pool\", provider = \"claude_code\", harness_model = \"{name}\" }}\n"
                );
            }
            t
        };
        let now = Utc::now();
        let fresh = || StoredLists::Rows(vec![listed("cc-1", "claude-opus-5-5", now)]);

        // The list is fresh: the alias is the reason, never a missing list.
        let cfg = RouterConfig::parse(&alias(1)).unwrap();
        let c = harness_model_checks(&cfg, &fresh(), now);
        assert_eq!(one_ok(&c), "not checked: 1 alias (not listable)");
        let cfg = RouterConfig::parse(&alias(2)).unwrap();
        let c = harness_model_checks(&cfg, &fresh(), now);
        assert_eq!(one_ok(&c), "not checked: 2 aliases (not listable)");

        // Beside a checked tier, an unchecked tier, or both.
        let both = format!("{}{ROUTED}", alias(1));
        let cfg = RouterConfig::parse(&both).unwrap();
        let rows = StoredLists::Rows(vec![
            listed("cc-1", "claude-opus-5-5", now),
            listed("ag-1", "gemini-9-flash-high", now),
        ]);
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(
            one_ok(&c),
            "no unlisted harness models · 1 tier checked · 1 alias (not listable)"
        );
        let c = harness_model_checks(&cfg, &fresh(), now);
        assert_eq!(
            one_ok(&c),
            "not checked: no fresh model list for 1 tier · 1 alias (not listable)"
        );
        let three = format!(
            "{both}
[[models]]
model = \"pro\"
[[models.tiers]]
target = {{ kind = \"subscription_pool\", provider = \"antigravity\", accounts = [\"ag-2\"], harness_model = \"gemini-9-pro\" }}
"
        );
        let cfg = RouterConfig::parse(&three).unwrap();
        let c = harness_model_checks(&cfg, &rows, now);
        assert_eq!(
            one_ok(&c),
            "no unlisted harness models · 1 tier checked · 1 unchecked (no fresh model list) \
             · 1 alias (not listable)"
        );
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

    /// A test keychain: answers `get` as told and counts the calls.
    /// `create` must never be reached from the doctor.
    enum Answer {
        Found(String),
        NotFound,
        Fails,
    }

    struct FakeKeychain {
        answer: Answer,
        gets: AtomicUsize,
    }

    impl FakeKeychain {
        fn new(answer: Answer) -> Self {
            Self {
                answer,
                gets: AtomicUsize::new(0),
            }
        }

        fn gets(&self) -> usize {
            self.gets.load(Ordering::SeqCst)
        }
    }

    impl KeychainHook for FakeKeychain {
        fn get(&self, service: &str) -> CoreResult<KeychainLookup> {
            assert_eq!(service, KEYCHAIN_SERVICE);
            self.gets.fetch_add(1, Ordering::SeqCst);
            match &self.answer {
                Answer::Found(v) => Ok(KeychainLookup::Found(v.clone())),
                Answer::NotFound => Ok(KeychainLookup::NotFound),
                Answer::Fails => Err(CoreError::Vault(
                    "keychain lookup failed (security exit 51)".into(),
                )),
            }
        }

        fn create(&self, _service: &str, _value: &str) -> CoreResult<()> {
            panic!("the doctor must never create a keychain item");
        }
    }

    /// A well-formed test key (32 bytes as hex), not a real one.
    fn test_key() -> String {
        "11".repeat(32)
    }

    /// The `private/master.key` the router itself would write.
    fn router_keyfile(data_dir: &Path) -> PathBuf {
        let private = data_dir.join("private");
        std::fs::create_dir_all(&private).unwrap();
        let key = MasterKey::load(&private, None, None).unwrap();
        let KeySource::Keyfile(path) = key.source() else {
            panic!("{:?}", key.source())
        };
        assert_eq!(path, &private.join(MASTER_KEY_FILE));
        path.clone()
    }

    #[test]
    fn vault_check_reports_each_key_source() {
        let dir = tempfile::tempdir().unwrap();
        let c = vault_check(dir.path(), None, None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "keyfile will be generated (0600) on first start");

        // A blank env value falls through to the keychain.
        let kc = FakeKeychain::new(Answer::NotFound);
        let c = vault_check(dir.path(), Some("  ".into()), Some(&kc));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "OS keychain (no key yet; created on first start)");
        assert_eq!(kc.gets(), 1);
        let kc = FakeKeychain::new(Answer::Found(test_key()));
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "OS keychain");

        let c = vault_check(dir.path(), Some("not a key".into()), None);
        assert!(!c.ok, "{c:?}");
        let c = vault_check(dir.path(), Some(test_key()), None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "from PILL_ROUTER_MASTER_KEY");

        let path = router_keyfile(dir.path());
        let c = vault_check(dir.path(), None, None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, format!("keyfile {}", path.display()));

        // A pre-layout keyfile is still found, and said to move.
        let legacy = dir.path().join(MASTER_KEY_FILE);
        std::fs::rename(&path, &legacy).unwrap();
        let c = vault_check(dir.path(), None, None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(
            c.detail,
            format!(
                "keyfile {} (moved into private/ on next start)",
                legacy.display()
            )
        );
    }

    /// Env, then the keychain when on, then the keyfile: the order
    /// `MasterKey::load` uses, so the doctor names the key the router uses.
    #[test]
    fn vault_check_follows_the_router_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let keyfile = router_keyfile(dir.path());
        let kc = FakeKeychain::new(Answer::Found(test_key()));

        // Env first: the keychain is not even asked.
        let c = vault_check(dir.path(), Some(test_key()), Some(&kc));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "from PILL_ROUTER_MASTER_KEY");
        let c = vault_check(dir.path(), Some("not a key".into()), Some(&kc));
        assert!(!c.ok, "{c:?}");
        assert_eq!(kc.gets(), 0);

        // Keychain mode with a stray keyfile: the keychain, as the router.
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(
            c.detail,
            format!("OS keychain · keyfile {} is not used", keyfile.display())
        );
        assert_eq!(kc.gets(), 1);
        let used = MasterKey::load(&dir.path().join("private"), None, Some(&kc)).unwrap();
        assert_eq!(used.source(), &KeySource::Keychain);

        let kc = FakeKeychain::new(Answer::NotFound);
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(
            c.detail,
            format!(
                "OS keychain (no key yet; created on first start) · keyfile {} is not used",
                keyfile.display()
            )
        );

        // A failing keychain fails closed, like the router: the keyfile is
        // no fallback.
        let kc = FakeKeychain::new(Answer::Fails);
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(!c.ok, "{c:?}");
        assert_eq!(
            c.detail,
            "OS keychain: vault error: keychain lookup failed (security exit 51)"
        );

        // A keychain value that does not decode fails without showing it.
        let kc = FakeKeychain::new(Answer::Found("not-a-key-value".into()));
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(!c.ok, "{c:?}");
        assert!(c.detail.starts_with("OS keychain: "), "{}", c.detail);
        assert!(!c.detail.contains("not-a-key-value"), "{}", c.detail);

        // Keychain off: the keyfile.
        let c = vault_check(dir.path(), None, None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, format!("keyfile {}", keyfile.display()));
    }

    /// The doctor reads the keyfile itself and has no create path: a
    /// missing keyfile (e.g. one a starting router just moved) is reported
    /// as missing and nothing is written.
    #[test]
    fn vault_check_never_creates_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        let keyfile = private.join(MASTER_KEY_FILE);
        for _ in 0..2 {
            let c = vault_check(dir.path(), None, None);
            assert!(c.ok && !c.warn, "{c:?}");
            assert_eq!(c.detail, "keyfile will be generated (0600) on first start");
        }
        assert!(!private.exists(), "the doctor made {}", private.display());
        assert_eq!(probe_keyfile(&keyfile), Keyfile::Missing);

        std::fs::create_dir_all(&private).unwrap();
        let c = vault_check(dir.path(), None, None);
        assert_eq!(c.detail, "keyfile will be generated (0600) on first start");
        // `FakeKeychain::create` panics if reached.
        let kc = FakeKeychain::new(Answer::NotFound);
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(c.ok, "{c:?}");
        assert_eq!(std::fs::read_dir(&private).unwrap().count(), 0);
        assert!(!dir.path().join(MASTER_KEY_FILE).exists());
    }

    /// A keyfile the router would refuse (mode, encoding) fails, naming the
    /// path and why but never the contents, and is left as it was.
    #[cfg(unix)]
    #[test]
    fn vault_check_fails_on_a_keyfile_the_router_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let path = router_keyfile(dir.path());
        Mode::set(&path, 0o644);
        let c = vault_check(dir.path(), None, None);
        assert!(!c.ok, "{c:?}");
        assert_eq!(
            c.detail,
            format!("keyfile {} must be 0600 (found 644)", path.display())
        );
        // The router refuses the same file.
        assert!(MasterKey::load(&dir.path().join("private"), None, None).is_err());

        Mode::set(&path, 0o600);
        std::fs::write(&path, "not-a-key-value\n").unwrap();
        let c = vault_check(dir.path(), None, None);
        assert!(!c.ok, "{c:?}");
        assert!(
            c.detail
                .starts_with(&format!("keyfile {}: ", path.display())),
            "{}",
            c.detail
        );
        assert!(!c.detail.contains("not-a-key-value"), "{}", c.detail);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not-a-key-value\n");

        // Not UTF-8 text (e.g. a raw 32-byte key): the router cannot read
        // it at all, so it fails here too rather than "could not read".
        std::fs::write(&path, [0xff; 32]).unwrap();
        let c = vault_check(dir.path(), None, None);
        assert!(!c.ok, "{c:?}");
        assert_eq!(
            c.detail,
            format!("keyfile {}: not UTF-8 text", path.display())
        );
        assert!(MasterKey::load(&dir.path().join("private"), None, None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), [0xff; 32]);

        // A directory where the keyfile goes: refused the same way.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let c = vault_check(dir.path(), None, None);
        assert!(!c.ok, "{c:?}");
        assert_eq!(
            c.detail,
            format!("keyfile {}: is a directory", path.display())
        );
        assert!(MasterKey::load(&dir.path().join("private"), None, None).is_err());
        assert!(path.is_dir());
    }

    /// `run` asks the OS keychain when `[vault] use_keychain` is on, as
    /// `MasterKey::load_default` does: off macOS that is a router that
    /// cannot start, so it fails.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn run_asks_the_keychain_when_the_config_turns_it_on() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("c.toml");
        let data_dir = dir.path().join("data").display().to_string();
        std::fs::write(
            &cfg_path,
            format!("[server]\ndata_dir = {data_dir:?}\n[vault]\nuse_keychain = true\n"),
        )
        .unwrap();
        let vault = |checks: Vec<Check>| {
            checks
                .into_iter()
                .find(|c| c.name == "vault_key")
                .expect("a vault_key check")
        };
        // Only when the env var does not decide it first.
        if std::env::var(pill_router_core::vault::MASTER_KEY_ENV)
            .is_ok_and(|v| !v.trim().is_empty())
        {
            eprintln!("skipped: PILL_ROUTER_MASTER_KEY is set");
            return;
        }
        let c = vault(run(Some(&cfg_path)));
        assert!(!c.ok, "{c:?}");
        assert!(
            c.detail.starts_with("OS keychain: ") && c.detail.ends_with("only supported on macOS"),
            "{}",
            c.detail
        );

        std::fs::write(&cfg_path, format!("[server]\ndata_dir = {data_dir:?}\n")).unwrap();
        let c = vault(run(Some(&cfg_path)));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "keyfile will be generated (0600) on first start");
    }

    /// A dangling `private/master.key` symlink is a warning, not "missing"
    /// (the router could not create a key through it either).
    #[cfg(unix)]
    #[test]
    fn vault_check_warns_on_a_dangling_keyfile_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir_all(&private).unwrap();
        let link = private.join(MASTER_KEY_FILE);
        let target = dir.path().join("gone.key");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let c = vault_check(dir.path(), None, None);
        assert!(c.ok && c.warn, "{c:?}");
        assert_eq!(status_label(&c), "warn");
        assert_eq!(
            c.detail,
            format!("{} is a symlink to a missing file", link.display())
        );
        assert!(!target.exists(), "the doctor wrote through the link");
    }

    /// Every path under `root`, sorted: what the doctor must leave as is.
    fn tree(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut todo = vec![root.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if std::fs::symlink_metadata(&p).unwrap().is_dir() {
                    todo.push(p.clone());
                }
                out.push(p);
            }
        }
        out.sort();
        out
    }

    /// Both the legacy and the `private/` keyfile: the router refuses to
    /// start before it picks a key source, so the doctor fails in every
    /// mode, with the router's words, and touches neither file.
    #[test]
    fn vault_check_fails_when_both_keyfiles_exist() {
        let dir = tempfile::tempdir().unwrap();
        let private = router_keyfile(dir.path());
        let legacy = dir.path().join(MASTER_KEY_FILE);
        std::fs::copy(&private, &legacy).unwrap();
        let before = tree(dir.path());
        let want = format!(
            "vault error: both {} and {} exist; remove the stale one",
            legacy.display(),
            private.display()
        );

        let found = FakeKeychain::new(Answer::Found(test_key()));
        // `FakeKeychain::create` panics if reached.
        let missing = FakeKeychain::new(Answer::NotFound);
        for (mode, c) in [
            ("keyfile", vault_check(dir.path(), None, None)),
            ("env", vault_check(dir.path(), Some(test_key()), None)),
            (
                "env+keychain",
                vault_check(dir.path(), Some(test_key()), Some(&found)),
            ),
            ("keychain", vault_check(dir.path(), None, Some(&found))),
            (
                "new keychain item",
                vault_check(dir.path(), None, Some(&missing)),
            ),
        ] {
            assert!(!c.ok, "{mode}: {c:?}");
            assert_eq!(status_label(&c), "FAIL", "{mode}");
            assert_eq!(c.detail, want, "{mode}");
        }
        // Refused before any key source is asked.
        assert_eq!(found.gets() + missing.gets(), 0);
        assert_eq!(tree(dir.path()), before, "the doctor changed the data dir");

        // The router refuses the same layout, in the same words.
        let refused = pill_router_core::layout::DataLayout::prepare(dir.path()).unwrap_err();
        assert_eq!(refused.to_string(), want);
        assert!(legacy.exists() && private.exists());
    }

    /// A key the router would generate (no keyfile, or no keychain item)
    /// next to an existing `private/vault.canary`: the router would make
    /// the key and then refuse to start, so the doctor fails and makes
    /// nothing.
    #[test]
    fn vault_check_fails_when_a_new_key_would_meet_an_existing_canary() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private");
        std::fs::create_dir_all(&private).unwrap();
        let sealed_with = MasterKey::load(&private, Some(test_key()), None).unwrap();
        pill_router_core::vault::Vault::new(sealed_with)
            .verify_canary(&private)
            .unwrap();
        let canary = private.join(CANARY_FILE);
        assert!(canary.is_file());
        let before = tree(dir.path());
        let refused = format!(
            "{} exists: a new key would not open this data directory; restore the original master key",
            canary.display()
        );

        let c = vault_check(dir.path(), None, None);
        assert!(!c.ok, "{c:?}");
        assert_eq!(status_label(&c), "FAIL");
        assert_eq!(c.detail, format!("no keyfile, and {refused}"));

        // `FakeKeychain::create` panics if reached.
        let kc = FakeKeychain::new(Answer::NotFound);
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(!c.ok, "{c:?}");
        assert_eq!(c.detail, format!("OS keychain has no key, and {refused}"));
        assert_eq!(kc.gets(), 1);
        assert_eq!(tree(dir.path()), before, "the doctor changed the data dir");

        // The usual way into it: `use_keychain` turned on for a keyfile
        // install. The keyfile is the original key, so the fix names it.
        let path = router_keyfile(dir.path());
        let before_keyfile = tree(dir.path());
        let kc = FakeKeychain::new(Answer::NotFound);
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(!c.ok, "{c:?}");
        assert_eq!(
            c.detail,
            format!(
                "OS keychain has no key, and {} exists: a new key would not open this data directory; \
                 turn vault.use_keychain off, or put the unused keyfile's key in the keychain \
                 · keyfile {} is not used",
                canary.display(),
                path.display()
            )
        );
        assert_eq!(
            tree(dir.path()),
            before_keyfile,
            "the doctor changed the data dir"
        );

        // A legacy keyfile is moved into `private/` and used, not replaced:
        // it is found, never "no keyfile".
        let legacy = dir.path().join(MASTER_KEY_FILE);
        std::fs::rename(&path, &legacy).unwrap();
        let c = vault_check(dir.path(), None, None);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(
            c.detail,
            format!(
                "keyfile {} (moved into private/ on next start)",
                legacy.display()
            )
        );
        std::fs::remove_file(&legacy).unwrap();
        assert_eq!(tree(dir.path()), before);

        // A key that exists is not new: no fail from the canary here.
        let kc = FakeKeychain::new(Answer::Found(test_key()));
        let c = vault_check(dir.path(), None, Some(&kc));
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "OS keychain");
        let c = vault_check(dir.path(), Some(test_key()), None);
        assert!(c.ok && !c.warn, "{c:?}");

        // A dangling canary symlink is still an entry the router trips on.
        #[cfg(unix)]
        {
            let sealed = std::fs::read(&canary).unwrap();
            std::fs::remove_file(&canary).unwrap();
            std::os::unix::fs::symlink(dir.path().join("gone.canary"), &canary).unwrap();
            let c = vault_check(dir.path(), None, None);
            assert!(!c.ok, "{c:?}");
            assert_eq!(c.detail, format!("no keyfile, and {refused}"));
            std::fs::remove_file(&canary).unwrap();
            std::fs::write(&canary, sealed).unwrap();
        }

        // The router would make a new keyfile and then refuse it.
        let fresh = MasterKey::load(&private, None, None).unwrap();
        assert!(
            pill_router_core::vault::Vault::new(fresh)
                .verify_canary(&private)
                .is_err()
        );
    }

    /// A path `open` did not find is `Dangling` only when it is a symlink:
    /// a regular file there was put there after the `open` (a router moving
    /// the legacy keyfile into `private/`) and is found by the next look.
    #[test]
    fn a_keyfile_that_appears_after_open_is_missing_not_dangling() {
        let dir = tempfile::tempdir().unwrap();
        let moved_in = dir.path().join(MASTER_KEY_FILE);
        std::fs::write(&moved_in, test_key()).unwrap();
        assert_eq!(
            not_found(std::fs::symlink_metadata(&moved_in)),
            Keyfile::Missing
        );
        let gone = dir.path().join("gone.key");
        assert_eq!(
            not_found(std::fs::symlink_metadata(&gone)),
            Keyfile::Missing
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link.key");
            std::os::unix::fs::symlink(&gone, &link).unwrap();
            assert_eq!(
                not_found(std::fs::symlink_metadata(&link)),
                Keyfile::Dangling
            );
        }
    }

    /// An unreadable `private/` is a warning naming the path and the
    /// cause, never "will be generated". In keychain mode the key comes
    /// from the keychain, so `private/` says nothing about it.
    #[cfg(unix)]
    #[test]
    fn vault_check_warns_when_private_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        drop(Database::open(dir.path()).unwrap());
        let private = dir.path().join("private");
        let kc = FakeKeychain::new(Answer::Found(test_key()));
        let (plain, keychain, skipped) = {
            let _restore = Mode(&private, 0o700);
            Mode::set(&private, 0o000);
            let skipped = ignores_modes(&private);
            let plain = vault_check(dir.path(), None, None);
            let keychain = vault_check(dir.path(), None, Some(&kc));
            (plain, keychain, skipped)
        };
        if skipped {
            return;
        }
        assert!(plain.ok && plain.warn, "{plain:?}");
        assert_eq!(status_label(&plain), "warn");
        assert_eq!(
            plain.detail,
            format!(
                "could not read {}: permission denied",
                private.join(MASTER_KEY_FILE).display()
            )
        );
        eprintln!(
            "checked: vault_key {} · {}",
            status_label(&plain),
            plain.detail
        );
        assert!(keychain.ok && !keychain.warn, "{keychain:?}");
        assert_eq!(keychain.detail, "OS keychain");
        // Readable again: the plain answer is back.
        let c = vault_check(dir.path(), None, None);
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
                "could not use the lockfile {}: permission denied",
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
