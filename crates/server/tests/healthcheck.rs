//! `pill-router healthcheck`: URL derivation and live probes.

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use std::net::SocketAddr;
use std::process::Command;
use std::time::Duration;

use pill_router::healthcheck::{check, url_for_bind};

const BIN: &str = env!("CARGO_BIN_EXE_pill-router");

#[test]
fn derives_loopback_urls_from_binds() {
    let cases = [
        ("0.0.0.0:8317", "http://127.0.0.1:8317/healthz"),
        ("[::]:8317", "http://[::1]:8317/healthz"),
        (":::8317", "http://[::1]:8317/healthz"),
        ("127.0.0.1:9000", "http://127.0.0.1:9000/healthz"),
        ("localhost:8317", "http://localhost:8317/healthz"),
        ("[::1]:18317", "http://[::1]:18317/healthz"),
        ("192.168.1.5:8080", "http://192.168.1.5:8080/healthz"),
        (":8317", "http://127.0.0.1:8317/healthz"),
    ];
    for (bind, want) in cases {
        assert_eq!(url_for_bind(bind).unwrap(), want, "{bind}");
    }
    for bad in ["0.0.0.0", "[::]", "0.0.0.0:http", "0.0.0.0:70000", "[::1"] {
        assert!(url_for_bind(bad).is_err(), "{bad}");
    }
}

async fn serve(status: StatusCode) -> SocketAddr {
    let app = Router::new().route("/healthz", get(move || async move { (status, "{}") }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

#[tokio::test]
async fn check_passes_only_on_200() {
    let ok = serve(StatusCode::OK).await;
    check(&format!("http://{ok}/healthz"), Duration::from_secs(3))
        .await
        .unwrap();

    let down = serve(StatusCode::SERVICE_UNAVAILABLE).await;
    let err = check(&format!("http://{down}/healthz"), Duration::from_secs(3))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("503"), "{err}");

    let redirect = serve(StatusCode::TEMPORARY_REDIRECT).await;
    assert!(
        check(
            &format!("http://{redirect}/healthz"),
            Duration::from_secs(3)
        )
        .await
        .is_err()
    );

    let port = closed_port();
    assert!(
        check(
            &format!("http://127.0.0.1:{port}/healthz"),
            Duration::from_secs(3)
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn cli_exit_codes() {
    let ok = serve(StatusCode::OK).await;
    let down = serve(StatusCode::INTERNAL_SERVER_ERROR).await;
    let port = closed_port();
    let run = |url: String| {
        tokio::task::spawn_blocking(move || {
            Command::new(BIN)
                .args(["healthcheck", "--url", &url])
                .env_remove("PILL_ROUTER_CONFIG")
                .env_remove("PILL_ROUTER_HEALTHCHECK_URL")
                .output()
                .unwrap()
        })
    };
    let out = run(format!("http://{ok}/healthz")).await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(format!("http://{down}/healthz")).await.unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unhealthy"));
    let out = run(format!("http://127.0.0.1:{port}/healthz"))
        .await
        .unwrap();
    assert!(!out.status.success());
}

#[tokio::test]
async fn cli_derives_url_from_config_bind() {
    let ok = serve(StatusCode::OK).await;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("pill-router.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nbind = \"0.0.0.0:{}\"\ndata_dir = {:?}\n",
            ok.port(),
            dir.path().join("data").display().to_string()
        ),
    )
    .unwrap();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(BIN)
            .arg("--config")
            .arg(&config)
            .arg("healthcheck")
            .env_remove("PILL_ROUTER_HEALTHCHECK_URL")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Read-only: no data directory is created.
    assert!(!dir.path().join("data").exists());
}

#[tokio::test]
async fn cli_prefers_the_recorded_listen_address() {
    let ok = serve(StatusCode::OK).await;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(data.join("private")).unwrap();
    // The config points at a closed port; the recorded address wins.
    std::fs::write(
        data.join("private").join("listen.addr"),
        format!("0.0.0.0:{}\n", ok.port()),
    )
    .unwrap();
    let config = dir.path().join("pill-router.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nbind = \"127.0.0.1:{}\"\ndata_dir = {:?}\n",
            closed_port(),
            data.display().to_string()
        ),
    )
    .unwrap();
    let out = tokio::task::spawn_blocking(move || {
        Command::new(BIN)
            .arg("--config")
            .arg(&config)
            .arg("healthcheck")
            .env_remove("PILL_ROUTER_HEALTHCHECK_URL")
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `serve --bind` on a non-default port: `healthcheck` follows it through
/// `listen.addr`, and a graceful shutdown removes the file.
#[cfg(unix)]
#[tokio::test]
async fn cli_follows_a_serve_bind_override() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let config = dir.path().join("pill-router.toml");
    // server.bind names a port nothing listens on.
    std::fs::write(
        &config,
        format!(
            "[server]\nbind = \"127.0.0.1:{}\"\ndata_dir = {:?}\n\n[pollers]\nenabled = false\n",
            closed_port(),
            data.display().to_string()
        ),
    )
    .unwrap();
    let port = closed_port();
    let mut child = Command::new(BIN)
        .arg("--config")
        .arg(&config)
        .args(["serve", "--bind", &format!("127.0.0.1:{port}")])
        .env_remove("PILL_ROUTER_PORTAL_PASSWORD")
        .env_remove("PILL_ROUTER_PORTAL_PASSWORD_FILE")
        .env_remove("PILL_ROUTER_MASTER_KEY")
        .env("PILL_ROUTER_LOG", "warn")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let addr_file = data.join("private").join("listen.addr");
    let healthcheck = || {
        let config = config.clone();
        tokio::task::spawn_blocking(move || {
            Command::new(BIN)
                .arg("--config")
                .arg(&config)
                .arg("healthcheck")
                .env_remove("PILL_ROUTER_HEALTHCHECK_URL")
                .output()
                .unwrap()
        })
    };
    let mut healthy = false;
    for _ in 0..300 {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("serve exited early: {status}");
        }
        if addr_file.exists() && healthcheck().await.unwrap().status.success() {
            healthy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !healthy {
        let _ = child.kill();
        panic!("healthcheck never passed via listen.addr");
    }
    assert_eq!(
        std::fs::read_to_string(&addr_file).unwrap().trim(),
        format!("127.0.0.1:{port}")
    );

    let status = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let mut exited = false;
    for _ in 0..300 {
        if child.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !exited {
        let _ = child.kill();
        panic!("serve did not stop on SIGTERM");
    }
    assert!(!addr_file.exists(), "listen.addr left behind");
    assert!(!healthcheck().await.unwrap().status.success());
}
