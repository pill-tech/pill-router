//! `pill-router doctor`: read-only environment checks.

use serde::Serialize;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pill_router_core::Database;
use pill_router_core::catalog::DiscoveredModel;
use pill_router_core::harness_offer::check_harness_models;
use pill_router_core::storage::DataDirLock;
use pill_router_core::vault::KeySource;
use pill_router_core::{MasterKey, RouterConfig, SubscriptionProvider};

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
    /// A database that could not be opened or read.
    Unreadable,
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
        StoredLists::Unreadable => {
            return vec![check(
                NAME,
                true,
                "not checked: could not read the stored model lists",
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

/// Every stored model list, read without taking the data-dir lock (the
/// router may be running).
fn stored_model_lists(data_dir: &Path) -> StoredLists {
    match Database::open_read_only(data_dir) {
        Ok(None) => StoredLists::Missing,
        Ok(Some(db)) => match db.list_discovered_models() {
            Ok(rows) => StoredLists::Rows(rows),
            Err(_) => StoredLists::Unreadable,
        },
        Err(_) => StoredLists::Unreadable,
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
        let c = harness_model_checks(&cfg, &StoredLists::Unreadable, now);
        assert_eq!(
            one_ok(&c),
            "not checked: could not read the stored model lists"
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
        assert!(matches!(
            stored_model_lists(dir.path()),
            StoredLists::Unreadable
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
