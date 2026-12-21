//! `pill-router upgrade`: replace the running router with the binary at its
//! configured path.
//!
//! Without `--hard` it asks the router for a hot swap (`SIGUSR2`, see
//! [`crate::handover`]) and waits for the answer: no connection is refused.
//! `--hard` stops the router and has it started again (the service
//! manager's restart): connections are refused until the new process is up.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::handover::{self, Phase, Request, Status};

/// Options of `pill-router upgrade`.
#[derive(Debug, Clone)]
pub struct Options {
    pub hard: bool,
    pub timeout: Duration,
}

/// The data directory the router uses, from the config file (read only).
/// A config the router would reject (it fails a check) still names its
/// data directory: `upgrade` then reaches the router, whose new process
/// refuses that config and rolls back with the reason.
pub fn data_dir(config: Option<&Path>) -> anyhow::Result<PathBuf> {
    let path = config
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("pill-router.toml"));
    if !path.exists() {
        return Ok(pill_router_core::RouterConfig::default().server.data_dir);
    }
    match pill_router_core::RouterConfig::load(&path) {
        Ok(cfg) => Ok(cfg.server.data_dir),
        Err(e) => {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?;
            match data_dir_from_text(&path, &text) {
                Some(dir) => {
                    eprintln!("warning: {}: {e}", path.display());
                    Ok(dir)
                }
                None => {
                    Err(anyhow::anyhow!(e)).with_context(|| format!("loading {}", path.display()))
                }
            }
        }
    }
}

/// `server.data_dir` (or the default) from a config that parses as TOML
/// or JSON but fails the router's checks. `None` when it does not parse.
fn data_dir_from_text(path: &Path, text: &str) -> Option<PathBuf> {
    let json = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let value: serde_json::Value = if json {
        serde_json::from_str(text).ok()?
    } else {
        serde_json::to_value(toml::from_str::<toml::Value>(text).ok()?).ok()?
    };
    Some(match value.pointer("/server/data_dir") {
        Some(serde_json::Value::String(d)) => PathBuf::from(d),
        Some(_) => return None,
        None => pill_router_core::RouterConfig::default().server.data_dir,
    })
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|p| *p > 0)
}

#[cfg(unix)]
fn pid_of(pid: u32) -> anyhow::Result<rustix::process::Pid> {
    i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .with_context(|| format!("{pid} is not a process id"))
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    pid_of(pid).is_ok_and(|p| rustix::process::test_kill_process(p).is_ok())
}

#[cfg(unix)]
fn signal(pid: u32, sig: rustix::process::Signal) -> anyhow::Result<()> {
    rustix::process::kill_process(pid_of(pid)?, sig)
        .with_context(|| format!("signalling process {pid}"))
}

/// The running router's PID as it recorded it, if that process is alive.
#[cfg(unix)]
fn running_pid(data_dir: &Path) -> Option<u32> {
    read_pid(&handover::pid_path(data_dir)).filter(|p| alive(*p))
}

/// `pill-router upgrade`. Prints progress; `Ok` once the new process
/// serves.
#[cfg(unix)]
pub async fn run(config: Option<&Path>, opts: &Options) -> anyhow::Result<()> {
    let data_dir = data_dir(config)?;
    if opts.hard {
        return hard(&data_dir, opts).await;
    }
    let pid_file = handover::pid_path(&data_dir);
    let Some(pid) = running_pid(&data_dir) else {
        bail!(
            "no running router recorded in {} (a router older than this release cannot hot swap; use `pill-router upgrade --hard`)",
            pid_file.display()
        );
    };
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let request = Request {
        nonce: nonce.clone(),
        timeout_secs: opts.timeout.as_secs(),
    };
    pill_router_core::layout::write_private_file(
        &handover::request_path(&data_dir),
        &serde_json::to_vec(&request)?,
    )
    .context("writing the upgrade request")?;
    println!("upgrade: asking router {pid} to hand over to a new process");
    signal(pid, rustix::process::Signal::USR2)?;

    let status_file = handover::status_path(&data_dir, &nonce);
    let result = follow(&data_dir, &nonce, pid, request.timeout()).await;
    let _ = std::fs::remove_file(&status_file);
    let status = result?;
    match status.phase {
        Some(Phase::Serving) => {
            let new_pid = status.new_pid.unwrap_or_default();
            let ready_to_serving = status
                .serving_ms
                .zip(status.ready_ms)
                .map(|(s, r)| s.saturating_sub(r));
            println!(
                "upgrade: done · new process {new_pid} serving · ready {} ms · ready→serving {} ms · {pid} finishes its in-flight requests, then exits",
                status.ready_ms.unwrap_or_default(),
                ready_to_serving.unwrap_or_default()
            );
            Ok(())
        }
        Some(Phase::Refused) => bail!(
            "upgrade refused: {}",
            status.error.unwrap_or_else(|| "no reason given".into())
        ),
        _ => bail!(
            "upgrade failed, router {pid} keeps serving: {}",
            status.error.unwrap_or_else(|| "no reason given".into())
        ),
    }
}

/// Wait for the router's final answer to `nonce`, printing each phase.
#[cfg(unix)]
async fn follow(
    data_dir: &Path,
    nonce: &str,
    pid: u32,
    timeout: Duration,
) -> anyhow::Result<Status> {
    // The router's own timeout covers the new process; allow for its
    // rollback (stop the new process, take the lock back) on top.
    let deadline = Instant::now() + timeout + Duration::from_secs(30);
    let mut seen = None;
    loop {
        if let Some(s) = Status::read(data_dir, nonce) {
            if s.phase != seen {
                seen = s.phase;
                match s.phase {
                    Some(Phase::Spawned) => println!(
                        "upgrade: started {} as process {}",
                        s.binary.as_deref().unwrap_or("the new binary"),
                        s.new_pid.unwrap_or_default()
                    ),
                    Some(Phase::Ready) => println!(
                        "upgrade: new process ready after {} ms (config, vault key, harnesses, schema checked)",
                        s.ready_ms.unwrap_or_default()
                    ),
                    Some(Phase::Released) => println!(
                        "upgrade: {pid} stopped accepting and released the data directory; new connections wait in the queue"
                    ),
                    _ => {}
                }
            }
            if s.phase.is_some_and(Phase::is_final) {
                return Ok(s);
            }
        }
        if !alive(pid) {
            // It may have exited right after its final answer.
            if let Some(s) =
                Status::read(data_dir, nonce).filter(|s| s.phase.is_some_and(Phase::is_final))
            {
                return Ok(s);
            }
            bail!("router {pid} exited during the upgrade");
        }
        if Instant::now() > deadline {
            bail!(
                "no answer from router {pid} within {} s (is it older than this release? use `pill-router upgrade --hard`)",
                timeout.as_secs() + 30
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The systemd unit running `pid`, from its cgroup: `(unit, user)`.
#[cfg(unix)]
fn systemd_unit(pid: u32) -> Option<(String, bool)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    unit_from_cgroup(&text)
}

/// `(unit, is a user unit)` from `/proc/<pid>/cgroup` text.
pub fn unit_from_cgroup(text: &str) -> Option<(String, bool)> {
    // cgroup v2 (`0::/path`), else the systemd v1 hierarchy.
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .or_else(|| {
            text.lines()
                .find_map(|l| l.split_once(":name=systemd:").map(|(_, p)| p))
        })?;
    let user = path.contains("/user@");
    let unit = path
        .split('/')
        .rev()
        .find(|seg| seg.ends_with(".service") && !seg.starts_with("user@"))?;
    Some((unit.to_string(), user))
}

/// `systemctl [--user] restart <unit>` when `unit`'s main process is
/// `pid` (never some other service `pid` merely runs under). `false` when
/// it is not, or systemctl refused (e.g. a system unit without root): the
/// caller stops the process and its supervisor restarts it.
#[cfg(unix)]
async fn systemctl_restart(unit: &str, user: bool, pid: u32) -> bool {
    let scope: &[&str] = if user { &["--user"] } else { &[] };
    let main = tokio::process::Command::new("systemctl")
        .args(scope)
        .args(["show", "-p", "MainPID", "--value", unit])
        .output()
        .await;
    let main_pid = main.ok().filter(|o| o.status.success()).and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .ok()
    });
    if main_pid != Some(pid) {
        return false;
    }
    let shown = format!(
        "systemctl {}restart {unit}",
        if user { "--user " } else { "" }
    );
    println!("upgrade --hard: {shown}");
    match tokio::process::Command::new("systemctl")
        .args(scope)
        .args(["restart", unit])
        .output()
        .await
    {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            eprintln!(
                "upgrade --hard: `{shown}` failed ({}); stopping the process instead",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            false
        }
        Err(e) => {
            eprintln!(
                "upgrade --hard: could not run systemctl ({e}); stopping the process instead"
            );
            false
        }
    }
}

/// `--hard`: today's stop-then-start.
#[cfg(unix)]
async fn hard(data_dir: &Path, opts: &Options) -> anyhow::Result<()> {
    // A router older than this release records no PID file; its lockfile
    // holds the PID too.
    let pid = running_pid(data_dir)
        .or_else(|| {
            read_pid(&data_dir.join(pill_router_core::storage::LOCK_FILE)).filter(|p| alive(*p))
        })
        .with_context(|| format!("no running router found for {}", data_dir.display()))?;
    println!(
        "upgrade --hard: restarting router {pid}; new connections are refused until the new process is up (drain plus start-up)"
    );
    let restarted = match systemd_unit(pid) {
        Some((unit, user)) => systemctl_restart(&unit, user, pid).await,
        None => false,
    };
    if !restarted {
        signal(pid, rustix::process::Signal::TERM)?;
        let until = Instant::now() + opts.timeout + Duration::from_secs(40);
        while alive(pid) {
            if Instant::now() > until {
                bail!("router {pid} did not stop");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!(
            "upgrade --hard: router {pid} stopped; waiting for its supervisor to start it again"
        );
    }
    let until = Instant::now() + opts.timeout;
    loop {
        if let Some(new) = running_pid(data_dir).filter(|p| *p != pid) {
            println!("upgrade --hard: done · new process {new} serving");
            return Ok(());
        }
        if Instant::now() > until {
            bail!(
                "router {pid} stopped, but no new router started within {} s; start it again",
                opts.timeout.as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(not(unix))]
pub async fn run(_config: Option<&Path>, _opts: &Options) -> anyhow::Result<()> {
    bail!("`pill-router upgrade` needs a Unix system; restart the router instead")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_the_router_rejects_still_names_its_data_dir() {
        let toml = Path::new("c.toml");
        assert_eq!(
            data_dir_from_text(
                toml,
                "[server]\ndata_dir = \"/srv/d\"\n[[accounts]]\nid = 1\n"
            ),
            Some(PathBuf::from("/srv/d"))
        );
        assert_eq!(
            data_dir_from_text(toml, "[pollers]\nenabled = false\n"),
            Some(pill_router_core::RouterConfig::default().server.data_dir)
        );
        assert_eq!(data_dir_from_text(toml, "[server\n"), None);
        assert_eq!(data_dir_from_text(toml, "[server]\ndata_dir = 7\n"), None);
        assert_eq!(
            data_dir_from_text(Path::new("c.json"), r#"{"server": {"data_dir": "/srv/j"}}"#),
            Some(PathBuf::from("/srv/j"))
        );
    }

    #[test]
    fn units_come_from_the_cgroup() {
        assert_eq!(
            unit_from_cgroup("0::/system.slice/pill-router.service\n"),
            Some(("pill-router.service".into(), false))
        );
        assert_eq!(
            unit_from_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/pill-router.service\n"
            ),
            Some(("pill-router.service".into(), true))
        );
        assert_eq!(
            unit_from_cgroup("12:pids:/\n1:name=systemd:/system.slice/router.service\n"),
            Some(("router.service".into(), false))
        );
        // A shell in a terminal session scope.
        assert_eq!(
            unit_from_cgroup("0::/user.slice/user-1000.slice/session-3.scope\n"),
            None
        );
        assert_eq!(unit_from_cgroup("0::/\n"), None);
    }
}
