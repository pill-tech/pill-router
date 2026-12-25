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
    let (dir, refused) = read_data_dir(&path)?;
    if let Some(e) = refused {
        eprintln!("warning: {}: {e}", path.display());
    }
    Ok(dir)
}

/// The data directory the config file at `path` names now, and why the router
/// would reject that file, if it would.
pub(crate) fn read_data_dir(
    path: &Path,
) -> anyhow::Result<(PathBuf, Option<pill_router_core::CoreError>)> {
    if !path.exists() {
        let default = pill_router_core::RouterConfig::default();
        return Ok((default.server.data_dir, None));
    }
    match pill_router_core::RouterConfig::load(path) {
        Ok(cfg) => Ok((cfg.server.data_dir, None)),
        Err(e) => {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            match data_dir_from_text(path, &text) {
                Some(dir) => Ok((dir, Some(e))),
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

#[cfg(unix)]
/// Whether a router holds the data-dir lock now. The probe takes the lock
/// for an instant when it is free (and lets it go); a data dir without a
/// lock file has never run a router.
pub(crate) fn lock_held(data_dir: &Path) -> anyhow::Result<bool> {
    use pill_router_core::storage::{DataDirLock, LOCK_FILE};
    let lock_file = data_dir.join(LOCK_FILE);
    if !lock_file.exists() {
        return Ok(false);
    }
    match DataDirLock::acquire(data_dir) {
        Ok(lock) => {
            drop(lock);
            Ok(false)
        }
        Err(pill_router_core::CoreError::AlreadyRunning(_)) => Ok(true),
        Err(e) => Err(anyhow::anyhow!(e))
            .with_context(|| format!("checking the data-dir lock {}", lock_file.display())),
    }
}

#[cfg(unix)]
/// Refuse a PID whose program is plainly not pill-router (`/proc/<pid>/exe`,
/// where it can be read): a recycled PID is never signalled.
fn check_program(pid: u32) -> anyhow::Result<()> {
    let Ok(target) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
        return Ok(());
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    // A binary replaced on disk reads `<name> (deleted)`.
    let name = name.strip_suffix(" (deleted)").unwrap_or(&name).to_string();
    let ours = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
    if name.starts_with("pill-router") || ours.as_deref() == Some(name.as_str()) {
        return Ok(());
    }
    bail!(
        "process {pid} runs {}, not pill-router; not signalling it",
        target.display()
    )
}

/// The running router's PID, once it is sure that PID is the router: a
/// router holds the data-dir lock, the lockfile names the PID, and the PID
/// runs pill-router. `None` when no router runs on `data_dir`.
#[cfg(unix)]
fn running_router(data_dir: &Path, recorded: Option<u32>) -> anyhow::Result<Option<u32>> {
    if !lock_held(data_dir)? {
        return Ok(None);
    }
    let holder = read_pid(&data_dir.join(pill_router_core::storage::LOCK_FILE));
    let pid = match (recorded, holder) {
        (Some(r), Some(h)) if r != h => bail!(
            "{} names process {r}, but process {h} holds the data-dir lock (an upgrade may be running; try again)",
            handover::pid_path(data_dir).display()
        ),
        (Some(p), _) | (None, Some(p)) => p,
        (None, None) => bail!(
            "a router holds the data-dir lock in {}, but no file names its process",
            data_dir.display()
        ),
    };
    if !alive(pid) {
        bail!(
            "a router holds the data-dir lock in {}, but process {pid} is not running",
            data_dir.display()
        );
    }
    check_program(pid)?;
    Ok(Some(pid))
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
    let Some(recorded) = read_pid(&pid_file) else {
        // No PID file: no router, or one older than this release.
        if lock_held(&data_dir)? {
            bail!(
                "the running router records no PID in {} (a router older than this release cannot hot swap; use `pill-router upgrade --hard`)",
                pid_file.display()
            );
        }
        bail!("no router is running on {}", data_dir.display());
    };
    let Some(pid) = running_router(&data_dir, Some(recorded))? else {
        bail!(
            "no router is running on {} ({} is left from an earlier run)",
            data_dir.display(),
            pid_file.display()
        );
    };
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let request = Request {
        nonce: nonce.clone(),
        timeout_secs: opts.timeout.as_secs(),
    };
    request
        .write(&data_dir)
        .context("writing the upgrade request")?;
    if let Err(e) = give_request_to_router_user(&data_dir, &nonce) {
        let _ = std::fs::remove_file(handover::request_path(&data_dir, &nonce));
        return Err(e);
    }
    println!("upgrade: asking router {pid} to hand over to a new process");
    if let Err(e) = signal(pid, rustix::process::Signal::USR2) {
        let _ = std::fs::remove_file(handover::request_path(&data_dir, &nonce));
        return Err(e);
    }

    let status_file = handover::status_path(&data_dir, &nonce);
    let result = follow(&data_dir, &nonce, pid, request.timeout(), FIRST_ANSWER).await;
    let _ = std::fs::remove_file(&status_file);
    let _ = std::fs::remove_file(handover::request_path(&data_dir, &nonce));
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

/// How long the router has to answer a request at all (its first status:
/// started, refused or failed comes at once).
const FIRST_ANSWER: Duration = Duration::from_secs(10);

/// The owner the request file must be handed to, if any: a root `upgrade`
/// (sudo) against a data directory another user owns writes a file that
/// user's router cannot read.
#[cfg(unix)]
fn request_owner(euid: u32, data_owner: (u32, u32)) -> Option<(u32, u32)> {
    (euid == 0 && data_owner.0 != 0).then_some(data_owner)
}

/// Make the request readable by the router (chown to the data directory's
/// owner under sudo). Fails at once when that is not possible.
#[cfg(unix)]
fn give_request_to_router_user(data_dir: &Path, nonce: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let private = pill_router_core::layout::DataLayout::of(data_dir).private;
    let meta = std::fs::metadata(&private)
        .with_context(|| format!("reading the owner of {}", private.display()))?;
    let euid = rustix::process::geteuid().as_raw();
    let Some((uid, gid)) = request_owner(euid, (meta.uid(), meta.gid())) else {
        return Ok(());
    };
    std::os::unix::fs::chown(handover::request_path(data_dir, nonce), Some(uid), Some(gid))
        .with_context(|| {
            format!(
                "handing the upgrade request to user {uid}, who owns {}; run `pill-router upgrade` as that user",
                private.display()
            )
        })
}

/// Wait for the router's final answer to `nonce`, printing each phase. No
/// answer at all within `first_answer` fails at once.
#[cfg(unix)]
async fn follow(
    data_dir: &Path,
    nonce: &str,
    pid: u32,
    timeout: Duration,
    first_answer: Duration,
) -> anyhow::Result<Status> {
    // The router's own timeout covers the new process; allow for its
    // rollback (stop the new process, take the lock back) on top.
    let started = Instant::now();
    let deadline = started + timeout + handover::FOLLOW_GRACE;
    let mut seen = None;
    let mut announced = false;
    loop {
        if let Some(s) = Status::read(data_dir, nonce) {
            // The new process is named once, even when its first phases
            // went by between two reads.
            if !announced && let Some(new_pid) = s.new_pid {
                announced = true;
                println!(
                    "upgrade: started {} as process {new_pid}",
                    s.binary.as_deref().unwrap_or("the new binary")
                );
            }
            if s.phase != seen {
                seen = s.phase;
                match s.phase {
                    Some(Phase::Ready) => println!(
                        "upgrade: new process ready after {} ms (config, bind, vault key, harnesses, schema checked)",
                        s.ready_ms.unwrap_or_default()
                    ),
                    Some(Phase::Released) => println!(
                        "upgrade: {pid} stopped accepting and released the data directory; new connections wait in the queue"
                    ),
                    Some(Phase::Prepared) => println!(
                        "upgrade: new process prepared after {} ms; handing over",
                        s.prepared_ms.unwrap_or_default()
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
        if seen.is_none() && !announced && started.elapsed() > first_answer {
            bail!(
                "router {pid} did not take the upgrade request within {} s: it cannot read it (run `pill-router upgrade` as the user the router runs as) or it is older than this release (use `pill-router upgrade --hard`)",
                first_answer.as_secs()
            );
        }
        if Instant::now() > deadline {
            bail!(
                "no answer from router {pid} within {} s (is it older than this release? use `pill-router upgrade --hard`)",
                (timeout + handover::FOLLOW_GRACE).as_secs()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The systemd unit running `pid`, from its cgroup: `(unit, user)`.
#[cfg(unix)]
fn systemd_unit(pid: u32) -> Option<(String, bool)> {
    handover::unit_from_cgroup(&handover::read_cgroup(Some(pid))?)
}

#[cfg(unix)]
/// The command that restarts `unit` by hand.
fn restart_command(unit: &str, user: bool) -> String {
    if user {
        format!("systemctl --user restart {unit} (as the user the router runs as)")
    } else {
        format!("sudo systemctl restart {unit}")
    }
}

/// `systemctl [--user] restart <unit>` when `unit`'s main process is
/// `pid`. Fails (naming the command to run by hand) when systemctl cannot
/// act: a process in a service is never stopped behind systemd's back,
/// which under `Restart=on-failure` would leave it down.
#[cfg(unix)]
async fn systemctl_restart(unit: &str, user: bool, pid: u32) -> anyhow::Result<()> {
    let scope: &[&str] = if user { &["--user"] } else { &[] };
    let by_hand = restart_command(unit, user);
    let main = tokio::process::Command::new("systemctl")
        .args(scope)
        .args(["show", "-p", "MainPID", "--value", unit])
        .output()
        .await;
    let main_pid = match main {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .ok(),
        Ok(o) => bail!(
            "router {pid} runs in the systemd unit {unit}, but `systemctl show` failed ({}); restart it with `{by_hand}`",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => bail!(
            "router {pid} runs in the systemd unit {unit}, but systemctl could not run ({e}); restart it with `{by_hand}`"
        ),
    };
    if main_pid != Some(pid) {
        bail!(
            "router {pid} runs in the systemd unit {unit}, whose main process is {}; restart the unit with `{by_hand}`",
            main_pid.map_or_else(|| "unknown".to_string(), |p| p.to_string())
        );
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
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => bail!(
            "`{shown}` failed ({}); restart it with `{by_hand}`",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => bail!("could not run systemctl ({e}); restart it with `{by_hand}`"),
    }
}

/// `--hard`: today's stop-then-start.
#[cfg(unix)]
async fn hard(data_dir: &Path, opts: &Options) -> anyhow::Result<()> {
    // The lock holder is the router (a router older than this release
    // records no PID file; its lockfile names it).
    let Some(pid) = running_router(data_dir, None)? else {
        bail!("no router is running on {}", data_dir.display());
    };
    println!(
        "upgrade --hard: restarting router {pid}; new connections are refused until the new process is up (drain plus start-up)"
    );
    match systemd_unit(pid) {
        Some((unit, user)) => systemctl_restart(&unit, user, pid).await?,
        None => {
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
    }
    let until = Instant::now() + opts.timeout;
    loop {
        let new = read_pid(&handover::pid_path(data_dir)).filter(|p| *p != pid && alive(*p));
        if let Some(new) = new {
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

    #[cfg(unix)]
    #[test]
    fn a_service_restart_names_the_command_to_run() {
        assert_eq!(
            restart_command("pill-router.service", false),
            "sudo systemctl restart pill-router.service"
        );
        assert!(
            restart_command("pill-router.service", true)
                .starts_with("systemctl --user restart pill-router.service")
        );
    }

    /// A PID whose program is not pill-router is never signalled.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pid_running_another_program_is_refused() {
        assert!(check_program(std::process::id()).is_ok());
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let err = check_program(other.id()).map_err(|e| e.to_string());
        let _ = other.kill();
        let _ = other.wait();
        assert!(err.unwrap_err().contains("not pill-router"));
    }

    /// A sudo run hands the request to the data directory's owner; a run as
    /// that owner (or as root over root's data) leaves it alone.
    #[cfg(unix)]
    #[test]
    fn a_root_request_goes_to_the_router_user() {
        assert_eq!(request_owner(0, (1000, 1000)), Some((1000, 1000)));
        assert_eq!(request_owner(0, (0, 0)), None);
        assert_eq!(request_owner(1000, (1000, 1000)), None);
    }

    /// A router that never picks the request up (it cannot read it, or is
    /// too old) is reported after the first-answer window, not after the
    /// whole timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn no_first_answer_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("private")).unwrap();
        let started = Instant::now();
        let err = follow(
            dir.path(),
            "0123456789abcdef0123456789abcdef",
            std::process::id(),
            Duration::from_secs(3600),
            Duration::from_millis(300),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("did not take the upgrade request"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn a_free_lock_or_no_lock_file_means_no_router() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!lock_held(dir.path()).unwrap());
        let held = pill_router_core::storage::DataDirLock::acquire(dir.path()).unwrap();
        assert!(lock_held(dir.path()).unwrap());
        drop(held);
        assert!(!lock_held(dir.path()).unwrap());
    }
}
