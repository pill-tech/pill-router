//! First-boot portal password bootstrap and `pill-router auth set-password`.

mod common;

use axum::http::StatusCode;
use serde_json::json;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::*;
use pill_router::auth::verify_password;
use pill_router::portal_bootstrap::{
    self, BootstrapOutcome, PORTAL_PASSWORD_ENV, PORTAL_PASSWORD_FILE_ENV, PasswordSource,
};
use pill_router_core::Database;

const BIN: &str = env!("CARGO_BIN_EXE_pill-router");

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
    let map: HashMap<String, OsString> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), OsString::from(v)))
        .collect();
    move |k| map.get(k).cloned()
}

fn stored_hash(db: &Database) -> String {
    db.portal_password_hash().unwrap().expect("password set")
}

#[test]
fn unset_variables_do_nothing() {
    let db = Database::open_in_memory().unwrap();
    let out = portal_bootstrap::bootstrap_from_env(&db, env_of(&[])).unwrap();
    assert_eq!(out, BootstrapOutcome::NotRequested);
    assert!(db.portal_password_hash().unwrap().is_none());
    // Empty values count as unset.
    let out = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[(PORTAL_PASSWORD_ENV, ""), (PORTAL_PASSWORD_FILE_ENV, "")]),
    )
    .unwrap();
    assert_eq!(out, BootstrapOutcome::NotRequested);
}

#[test]
fn seeds_from_env_when_unset() {
    let db = Database::open_in_memory().unwrap();
    let out = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[(PORTAL_PASSWORD_ENV, "correct horse battery\n")]),
    )
    .unwrap();
    assert_eq!(out, BootstrapOutcome::Seeded(PasswordSource::Env));
    let hash = stored_hash(&db);
    assert!(hash.starts_with("$argon2id$"));
    assert!(verify_password("correct horse battery", &hash));
    assert!(!verify_password("correct horse battery\n", &hash));
}

#[test]
fn seeds_from_file_when_unset() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pw");
    std::fs::write(&file, " spaced-secret-1 \r\n").unwrap();
    let db = Database::open_in_memory().unwrap();
    let out = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[(PORTAL_PASSWORD_FILE_ENV, file.to_str().unwrap())]),
    )
    .unwrap();
    assert_eq!(out, BootstrapOutcome::Seeded(PasswordSource::File(file)));
    let hash = stored_hash(&db);
    // Only the trailing newline is dropped; spaces are part of the password.
    assert!(verify_password(" spaced-secret-1 ", &hash));
    assert!(!verify_password("spaced-secret-1", &hash));
}

#[test]
fn existing_password_is_never_overwritten() {
    let db = Database::open_in_memory().unwrap();
    portal_bootstrap::set_portal_password(&db, "original-password").unwrap();
    let before = stored_hash(&db);
    let epoch = db.portal_session_epoch().unwrap();

    let out = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[(PORTAL_PASSWORD_ENV, "different-password")]),
    )
    .unwrap();
    assert_eq!(out, BootstrapOutcome::KeptExisting(PasswordSource::Env));
    assert_eq!(stored_hash(&db), before);
    assert!(verify_password("original-password", &stored_hash(&db)));
    assert_eq!(
        db.portal_session_epoch().unwrap(),
        epoch,
        "sessions untouched"
    );

    // Kept even when the new value would be invalid.
    let out = portal_bootstrap::bootstrap_from_env(&db, env_of(&[(PORTAL_PASSWORD_ENV, "short")]))
        .unwrap();
    assert_eq!(out, BootstrapOutcome::KeptExisting(PasswordSource::Env));
    assert_eq!(stored_hash(&db), before);
}

#[test]
fn short_password_fails_and_stores_nothing() {
    let db = Database::open_in_memory().unwrap();
    let err =
        portal_bootstrap::bootstrap_from_env(&db, env_of(&[(PORTAL_PASSWORD_ENV, "1234567\n")]))
            .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("at least 8 characters"), "{msg}");
    assert!(msg.contains(PORTAL_PASSWORD_ENV), "{msg}");
    assert!(!msg.contains("1234567"), "secret leaked: {msg}");
    assert!(db.portal_password_hash().unwrap().is_none());
}

#[test]
fn both_variables_set_is_an_error() {
    let db = Database::open_in_memory().unwrap();
    let err = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[
            (PORTAL_PASSWORD_ENV, "password-one"),
            (PORTAL_PASSWORD_FILE_ENV, "/nonexistent"),
        ]),
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("set only one"), "{msg}");
    assert!(db.portal_password_hash().unwrap().is_none());
}

#[test]
fn missing_password_file_is_an_error() {
    let db = Database::open_in_memory().unwrap();
    let err = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[(PORTAL_PASSWORD_FILE_ENV, "/nonexistent/pill-router-pw")]),
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("/nonexistent/pill-router-pw"), "{msg}");
}

#[test]
fn stored_password_never_reads_the_file() {
    let db = Database::open_in_memory().unwrap();
    portal_bootstrap::set_portal_password(&db, "original-password").unwrap();
    let before = stored_hash(&db);
    // The secret was removed after first boot but the variable is still set.
    let missing = PathBuf::from("/nonexistent/pill-router-pw");
    let out = portal_bootstrap::bootstrap_from_env(
        &db,
        env_of(&[(PORTAL_PASSWORD_FILE_ENV, missing.to_str().unwrap())]),
    )
    .unwrap();
    assert_eq!(
        out,
        BootstrapOutcome::KeptExisting(PasswordSource::File(missing))
    );
    assert_eq!(stored_hash(&db), before);
}

#[test]
fn spec_from_env_does_not_open_the_file() {
    let spec = portal_bootstrap::spec_from_env(env_of(&[(
        PORTAL_PASSWORD_FILE_ENV,
        "/nonexistent/pill-router-pw",
    )]))
    .unwrap()
    .expect("requested");
    assert_eq!(
        spec.source(),
        PasswordSource::File(PathBuf::from("/nonexistent/pill-router-pw"))
    );
    let spec = portal_bootstrap::spec_from_env(env_of(&[(PORTAL_PASSWORD_ENV, "abc-secret-1")]))
        .unwrap()
        .expect("requested");
    assert!(!format!("{spec:?}").contains("abc-secret-1"));
    // Both set fails even though nothing is read.
    assert!(
        portal_bootstrap::spec_from_env(env_of(&[
            (PORTAL_PASSWORD_ENV, "password-one"),
            (PORTAL_PASSWORD_FILE_ENV, "/nonexistent"),
        ]))
        .is_err()
    );
}

#[test]
fn stdin_reader_rejects_invalid_utf8() {
    let err = portal_bootstrap::read_password_stdin(&b"bad-\xff-password\n"[..]).unwrap_err();
    assert!(err.to_string().contains("not UTF-8"), "{err}");
}

#[test]
fn stdin_reader_strips_one_newline() {
    let pw = portal_bootstrap::read_password_stdin(&b"from-stdin-pw\n\n"[..]).unwrap();
    assert_eq!(pw.expose(), "from-stdin-pw\n");
    let pw = portal_bootstrap::read_password_stdin(&b"from-stdin-pw\r\n"[..]).unwrap();
    assert_eq!(pw.expose(), "from-stdin-pw");
    let big = vec![b'a'; 5000];
    assert!(portal_bootstrap::read_password_stdin(&big[..]).is_err());
    // Exactly the limit is accepted.
    let max = vec![b'a'; 4096];
    assert_eq!(
        portal_bootstrap::read_password_stdin(&max[..])
            .unwrap()
            .expose()
            .len(),
        4096
    );
}

async fn login_cookie(h: &Harness, password: &str) -> String {
    let r = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/login",
            json!({"password": password}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let cookie = r.headers["set-cookie"].to_str().unwrap();
    cookie.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn set_portal_password_ends_existing_sessions() {
    let h = harness().await;
    portal_bootstrap::set_portal_password(&h.services.db, "first-password").unwrap();
    h.services
        .config
        .update(|c| {
            c.auth.portal = pill_router_core::config::PortalAuthMode::Password;
            Ok(())
        })
        .unwrap();
    let cookie = login_cookie(&h, "first-password").await;
    let r = send(&h.app, get("/api/auth/settings", &[("cookie", &cookie)])).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["portal_password_set"], true);

    portal_bootstrap::set_portal_password(&h.services.db, "second-password").unwrap();
    let r = send(&h.app, get("/api/auth/settings", &[("cookie", &cookie)])).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "old session survived");

    let r = send(
        &h.app,
        json_req(
            "POST",
            "/api/auth/login",
            json!({"password": "first-password"}),
            &[],
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    login_cookie(&h, "second-password").await;
}

// ------------------------------------------------------------ CLI (binary)

/// A config file with a data dir inside `dir`.
fn write_config(dir: &Path, portal_password: bool) -> PathBuf {
    let path = dir.join("pill-router.toml");
    let text = format!(
        "[server]\nbind = \"127.0.0.1:0\"\ndata_dir = {:?}\n\n[auth]\nportal = \"{}\"\n\n[pollers]\nenabled = false\n",
        dir.join("data").display().to_string(),
        if portal_password { "password" } else { "none" },
    );
    std::fs::write(&path, text).unwrap();
    path
}

fn cli(config: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.arg("--config")
        .arg(config)
        .env_remove(PORTAL_PASSWORD_ENV)
        .env_remove(PORTAL_PASSWORD_FILE_ENV)
        .env_remove("PILL_ROUTER_MASTER_KEY")
        .env("PILL_ROUTER_LOG", "warn");
    c
}

fn open_db(dir: &Path) -> Database {
    Database::open(&dir.join("data")).unwrap()
}

#[test]
fn cli_set_password_from_file_and_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);

    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "file-password-1\n").unwrap();
    let out = cli(&config)
        .args(["auth", "set-password", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("Portal password updated"), "{stdout}");
    assert!(!stdout.contains("file-password-1") && !stdout.contains("argon2"));
    {
        let db = open_db(dir.path());
        assert!(verify_password("file-password-1", &stored_hash(&db)));
        assert_eq!(db.portal_session_epoch().unwrap(), 1);
    }

    let mut child = cli(&config)
        .args(["auth", "set-password", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin-password-2\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let db = open_db(dir.path());
    let hash = stored_hash(&db);
    assert!(verify_password("stdin-password-2", &hash));
    assert!(!verify_password("file-password-1", &hash));
    assert_eq!(
        db.portal_session_epoch().unwrap(),
        2,
        "sessions invalidated"
    );
}

#[test]
fn cli_set_password_requires_exactly_one_input() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "file-password-1\n").unwrap();

    let none = cli(&config)
        .args(["auth", "set-password"])
        .output()
        .unwrap();
    assert!(!none.status.success());
    let both = cli(&config)
        .args(["auth", "set-password", "--stdin", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    assert!(!both.status.success());
    // A positional password is refused.
    let positional = cli(&config)
        .args(["auth", "set-password", "file-password-1"])
        .output()
        .unwrap();
    assert!(!positional.status.success());
    assert!(
        !dir.path()
            .join("data")
            .join("private")
            .join("pill-router.db")
            .exists()
    );
}

#[test]
fn cli_set_password_rejects_short_password() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "short\n").unwrap();
    let out = cli(&config)
        .args(["auth", "set-password", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("at least 8 characters"), "{stderr}");
}

#[test]
fn cli_set_password_refuses_while_router_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let held = open_db(dir.path());
    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "file-password-1\n").unwrap();
    let out = cli(&config)
        .args(["auth", "set-password", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("stop it first"), "{stderr}");
    assert!(held.portal_password_hash().unwrap().is_none());
}

/// A `pill-router serve` child, killed on drop (the data-dir lock goes with it).
struct Server {
    child: std::process::Child,
    base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn start_server(config: &Path, envs: &[(&str, &str)]) -> Server {
    start_server_logged(config, envs, None).await
}

/// Like [`start_server`], with stdout and stderr appended to `log` when given.
async fn start_server_logged(config: &Path, envs: &[(&str, &str)], log: Option<&Path>) -> Server {
    let port = free_port();
    let mut c = cli(config);
    c.args(["serve", "--bind", &format!("127.0.0.1:{port}")]);
    match log {
        Some(log) => {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .unwrap();
            c.stdout(f.try_clone().unwrap()).stderr(f);
        }
        None => {
            c.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    for (k, v) in envs {
        c.env(k, v);
    }
    let mut server = Server {
        child: c.spawn().unwrap(),
        base: format!("http://127.0.0.1:{port}"),
    };
    let client = reqwest::Client::new();
    for _ in 0..300 {
        if let Some(status) = server.child.try_wait().unwrap() {
            panic!("serve exited early: {status}");
        }
        if let Ok(r) = client.get(format!("{}/healthz", server.base)).send().await {
            if r.status() == 200 {
                return server;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("serve did not become healthy");
}

async fn http_login(base: &str, password: &str) -> (u16, Option<String>) {
    let r = reqwest::Client::new()
        .post(format!("{base}/api/auth/login"))
        .json(&json!({"password": password}))
        .send()
        .await
        .unwrap();
    let cookie = r
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap().to_string());
    (r.status().as_u16(), cookie)
}

async fn settings_status(base: &str, cookie: &str) -> u16 {
    reqwest::Client::new()
        .get(format!("{base}/api/auth/settings"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn serve_bootstrap_then_cli_rotation_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);

    // First boot seeds the password from the environment.
    let server = start_server(&config, &[(PORTAL_PASSWORD_ENV, "first-password")]).await;
    let (status, cookie) = http_login(&server.base, "first-password").await;
    assert_eq!(status, 200);
    let cookie = cookie.expect("session cookie");
    assert_eq!(settings_status(&server.base, &cookie).await, 200);
    drop(server);

    // A restart with a different bootstrap value keeps the stored password
    // and the existing session.
    let pw_file = dir.path().join("boot-pw.txt");
    std::fs::write(&pw_file, "other-password\n").unwrap();
    let server = start_server(
        &config,
        &[(PORTAL_PASSWORD_FILE_ENV, pw_file.to_str().unwrap())],
    )
    .await;
    assert_eq!(http_login(&server.base, "other-password").await.0, 401);
    assert_eq!(settings_status(&server.base, &cookie).await, 200);
    drop(server);

    // Router stopped: rotate from the CLI over stdin.
    let mut child = cli(&config)
        .args(["auth", "set-password", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"rotated-password\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let server = start_server(&config, &[]).await;
    assert_eq!(
        settings_status(&server.base, &cookie).await,
        401,
        "old session survived rotation"
    );
    assert_eq!(http_login(&server.base, "first-password").await.0, 401);
    let (status, fresh) = http_login(&server.base, "rotated-password").await;
    assert_eq!(status, 200);
    assert_eq!(settings_status(&server.base, &fresh.unwrap()).await, 200);
}

fn serve_failure(config: &Path, envs: &[(&str, &str)]) -> String {
    let mut c = cli(config);
    c.args(["serve", "--bind", "127.0.0.1:0"]);
    for (k, v) in envs {
        c.env(k, v);
    }
    let mut child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(!status.success(), "serve should fail");
            let out = child.wait_with_output().unwrap();
            return format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("serve kept running");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn serve_fails_fast_on_short_bootstrap_password() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let out = serve_failure(&config, &[(PORTAL_PASSWORD_ENV, "short")]);
    assert!(out.contains("at least 8 characters"), "{out}");
    assert!(!out.contains("short\""), "{out}");
    let db = open_db(dir.path());
    assert!(db.portal_password_hash().unwrap().is_none());
}

#[test]
fn serve_fails_fast_when_both_variables_are_set() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "file-password-1\n").unwrap();
    let out = serve_failure(
        &config,
        &[
            (PORTAL_PASSWORD_ENV, "env-password-1"),
            (PORTAL_PASSWORD_FILE_ENV, pw_file.to_str().unwrap()),
        ],
    );
    assert!(out.contains("set only one"), "{out}");
    // Fails before the data directory is created.
    assert!(!dir.path().join("data").exists());
}

#[test]
fn serve_fails_fast_on_missing_password_file_with_fresh_db() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let missing = dir.path().join("no-such-secret");
    let out = serve_failure(
        &config,
        &[(PORTAL_PASSWORD_FILE_ENV, missing.to_str().unwrap())],
    );
    assert!(out.contains("no-such-secret"), "{out}");
    assert!(out.contains(PORTAL_PASSWORD_FILE_ENV), "{out}");
    let db = open_db(dir.path());
    assert!(db.portal_password_hash().unwrap().is_none());
}

#[test]
fn serve_fails_fast_when_both_variables_are_set_even_with_a_stored_password() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    // Hold the data-dir lock: a failure that opened the database would
    // report "already running" instead of the variable conflict.
    let held = open_db(dir.path());
    portal_bootstrap::set_portal_password(&held, "stored-password").unwrap();
    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "file-password-1\n").unwrap();
    let out = serve_failure(
        &config,
        &[
            (PORTAL_PASSWORD_ENV, "env-password-1"),
            (PORTAL_PASSWORD_FILE_ENV, pw_file.to_str().unwrap()),
        ],
    );
    assert!(out.contains("set only one"), "{out}");
    assert!(
        !out.contains("already running") && !out.contains("stop it first"),
        "{out}"
    );
}

#[tokio::test]
async fn deleted_password_file_after_first_boot_restarts_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let secret = dir.path().join("portal-password");
    std::fs::write(&secret, "secret-from-file\n").unwrap();
    let envs = [(PORTAL_PASSWORD_FILE_ENV, secret.to_str().unwrap())];

    let server = start_server(&config, &envs).await;
    assert_eq!(http_login(&server.base, "secret-from-file").await.0, 200);
    drop(server);

    // The secret is gone but the variable is still set: no crash loop.
    std::fs::remove_file(&secret).unwrap();
    let log = dir.path().join("serve.log");
    let server = start_server_logged(&config, &envs, Some(&log)).await;
    assert_eq!(http_login(&server.base, "secret-from-file").await.0, 200);
    drop(server);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("already set and was kept"), "{text}");
}

#[tokio::test]
async fn no_password_logs_lockout_and_login_explains_the_fix() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let log = dir.path().join("serve.log");
    let server = start_server_logged(&config, &[], Some(&log)).await;
    let r = reqwest::Client::new()
        .post(format!("{}/api/auth/login", server.base))
        .json(&json!({"password": "anything-at-all"}))
        .send()
        .await
        .unwrap();
    let status = r.status().as_u16();
    let body = r.text().await.unwrap();
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("no portal password is set"), "{body}");
    assert!(body.contains(PORTAL_PASSWORD_ENV), "{body}");
    assert!(body.contains("auth set-password --stdin"), "{body}");
    drop(server);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("portal sign-in is locked"), "{text}");
    assert!(text.contains(PORTAL_PASSWORD_FILE_ENV), "{text}");
    assert!(text.contains("auth set-password --stdin"), "{text}");
}

#[tokio::test]
async fn seeded_password_logs_no_lockout() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), true);
    let log = dir.path().join("serve.log");
    let server = start_server_logged(
        &config,
        // The seed confirmation is an info line (the harness default is warn).
        &[
            (PORTAL_PASSWORD_ENV, "first-password"),
            ("PILL_ROUTER_LOG", "info"),
        ],
        Some(&log),
    )
    .await;
    drop(server);
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("initial portal password seeded"), "{text}");
    assert!(!text.contains("portal sign-in is locked"), "{text}");
}

#[test]
fn cli_set_password_reports_the_data_dir_and_guards_relative_paths() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("pill-router.toml");
    std::fs::write(
        &config,
        "[server]\nbind = \"127.0.0.1:0\"\ndata_dir = \"data\"\n\n[auth]\nportal = \"password\"\n",
    )
    .unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let pw_file = dir.path().join("pw.txt");
    std::fs::write(&pw_file, "relative-password\n").unwrap();

    // Relative data_dir that does not exist under the cwd: refused.
    let out = cli(&config)
        .current_dir(elsewhere.path())
        .args(["auth", "set-password", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--create"), "{stderr}");
    assert!(stderr.contains("relative"), "{stderr}");
    assert!(!elsewhere.path().join("data").exists());

    // From the config directory with --create: works and says where.
    let out = cli(&config)
        .current_dir(dir.path())
        .args(["auth", "set-password", "--create", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("Using data directory:"), "{stdout}");
    assert!(stdout.contains("Initialized a new database"), "{stdout}");
    let db = open_db(dir.path());
    assert!(verify_password("relative-password", &stored_hash(&db)));
    drop(db);

    // Existing relative data dir: no --create needed, no "Initialized".
    let out = cli(&config)
        .current_dir(dir.path())
        .args(["auth", "set-password", "--password-file"])
        .arg(&pw_file)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!stdout.contains("Initialized"), "{stdout}");
}
