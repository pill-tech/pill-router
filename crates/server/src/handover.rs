//! Hot-swap upgrades: the running router hands its listening socket to a
//! freshly started copy of its binary, so no connection is ever refused.
//!
//! 1. `pill-router upgrade` (or `systemctl reload`) sends `SIGUSR2`.
//! 2. The old process starts the binary at its configured path with the
//!    listening socket as fd 3 (`LISTEN_FDS=1`) and a control channel (a
//!    Unix socket pair) on its stdin.
//! 3. The new process checks itself before anything changes (config, bind,
//!    vault key, harness binaries, no pending schema migration) and says
//!    `ready`.
//! 4. The old process stops accepting (the socket stays open: new connects
//!    queue in the kernel backlog; open connections keep being served),
//!    stops its background work, flushes, releases the data-dir lock and
//!    says `released`.
//! 5. The new process takes the lock and bootstraps, without accepting
//!    yet, and says `prepared`.
//! 6. Only while its deadline has not passed, the old process hands the
//!    service manager's main PID to the new one (`MAINPID=`, confirmed with
//!    `BARRIER=1`), starts draining (every response closes its connection)
//!    and says `commit`. Otherwise it says `abort`.
//! 7. On `commit` the new process accepts on the inherited socket, records
//!    its PID and address, says `READY=1` to systemd and `serving` to the
//!    old process, which drains its in-flight requests and exits.
//!
//! The old process follows the config file until it exits: whoever is still
//! connected to it is held to the rules saved since, and a setting it saves
//! undoes none of them. Where its version does not know all of it, it saves
//! nothing and refuses `/api/*`, `/mcp` and `/acp*`
//! ([`pill_router_core::ConfigStore::follow_after_handover`]).
//!
//! Before `commit` the new process exits on `abort`, a closed channel or
//! `SIGTERM`, having accepted nothing and recorded nothing; the old one
//! takes its lock back, rewrites its files, restarts its background work
//! and accepts again.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Set in the new process to the old one's PID; its stdin is the control
/// channel.
pub const UPGRADE_FROM_ENV: &str = "PILL_ROUTER_UPGRADE_FROM";
/// How long the new process has to be prepared unless asked otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounds on a requested timeout.
pub const MIN_TIMEOUT_SECS: u64 = 5;
pub const MAX_TIMEOUT_SECS: u64 = 3600;
/// How long `pill-router upgrade` waits past its timeout for the answer
/// (the old process's rollback: stop the new process, take the lock back).
/// A request older than its timeout plus this is no longer waited on.
pub const FOLLOW_GRACE: Duration = Duration::from_secs(30);
/// Under `<data_dir>/private`: the running router's PID.
pub const PID_FILE: &str = "router.pid";
/// How long the old process keeps trying to take the lock back after a
/// failed handover (the stopped new process may still be exiting).
const RELOCK_FOR: Duration = Duration::from_secs(10);
/// How long the old process waits for systemd to confirm the main PID moved.
const BARRIER_WAIT: Duration = Duration::from_secs(5);
/// Debug builds only: milliseconds a new process waits between `released`
/// and its bootstrap (tests make a handover miss its deadline).
pub const TEST_PREPARE_DELAY_ENV: &str = "PILL_ROUTER_TEST_PREPARE_DELAY_MS";
/// Debug builds only: a file a new process waits for between `released` and
/// its bootstrap (tests do something in that window, however long it takes).
pub const TEST_PREPARE_GATE_ENV: &str = "PILL_ROUTER_TEST_PREPARE_GATE";
/// How long it waits for that file: less than [`DEFAULT_TIMEOUT`], so that a
/// test that never makes it fails with the reason.
#[cfg(debug_assertions)]
const TEST_PREPARE_GATE_WAIT: Duration = Duration::from_secs(45);
/// Debug builds only: milliseconds an old process waits after its drain,
/// before it exits (tests kill the new process in that window).
pub const TEST_EXIT_DELAY_ENV: &str = "PILL_ROUTER_TEST_EXIT_DELAY_MS";
/// Debug builds only: cgroup text read instead of `/proc/<pid>/cgroup`
/// (tests run under whatever service runs the test runner).
pub const TEST_CGROUP_ENV: &str = "PILL_ROUTER_TEST_CGROUP";

/// Path of the PID file for `data_dir`.
pub fn pid_path(data_dir: &Path) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .private
        .join(PID_FILE)
}

/// Path of the request file `pill-router upgrade` writes for `nonce`.
pub fn request_path(data_dir: &Path, nonce: &str) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .private
        .join(format!("upgrade-{nonce}.request"))
}

/// Path of the status file `pill-router upgrade` waits on for `nonce`.
pub fn status_path(data_dir: &Path, nonce: &str) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .private
        .join(format!("upgrade-{nonce}.status"))
}

/// A nonce is 32 lowercase hex digits (it names a file).
pub fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 32
        && nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What `pill-router upgrade` asks for, one file per request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub nonce: String,
    pub timeout_secs: u64,
}

impl Request {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
    }

    /// Write this request where the router looks for it.
    pub fn write(&self, data_dir: &Path) -> anyhow::Result<()> {
        pill_router_core::layout::write_private_file(
            &request_path(data_dir, &self.nonce),
            &serde_json::to_vec(self)?,
        )?;
        Ok(())
    }

    /// Take (read and remove) every pending request, oldest first. A
    /// malformed one, or one whose `upgrade` command has stopped waiting,
    /// is dropped.
    pub fn take_pending(data_dir: &Path) -> Vec<Request> {
        Self::take_pending_at(data_dir, SystemTime::now())
    }

    /// [`Request::take_pending`] with each request aged against `now` (a
    /// file modified after `now` counts as age 0).
    fn take_pending_at(data_dir: &Path, now: SystemTime) -> Vec<Request> {
        let private = pill_router_core::layout::DataLayout::of(data_dir).private;
        let Ok(entries) = std::fs::read_dir(&private) else {
            return Vec::new();
        };
        let mut found: Vec<(SystemTime, Request)> = Vec::new();
        for e in entries.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let Some(nonce) = name
                .strip_prefix("upgrade-")
                .and_then(|n| n.strip_suffix(".request"))
            else {
                continue;
            };
            if !valid_nonce(nonce) {
                continue;
            }
            let path = e.path();
            let modified = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let text = std::fs::read_to_string(&path).ok();
            let _ = std::fs::remove_file(&path);
            let Some(req) = text.and_then(|t| serde_json::from_str::<Request>(&t).ok()) else {
                continue;
            };
            let waited = now.duration_since(modified).unwrap_or_default();
            if req.nonce != nonce || waited > req.timeout() + FOLLOW_GRACE {
                continue;
            }
            found.push((modified, req));
        }
        found.sort_by_key(|(m, _)| *m);
        found.into_iter().map(|(_, r)| r).collect()
    }
}

/// Phases a handover reports, in order.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The new process was started.
    Spawned,
    /// It passed its checks.
    Ready,
    /// The old process stopped accepting and let the lock go.
    Released,
    /// The new process bootstrapped and waits for `commit`.
    Prepared,
    /// The new process accepts connections. Done.
    Serving,
    /// The handover failed; the old process serves on.
    Failed,
    /// Not attempted (unsupported here, or one is already running).
    Refused,
}

impl Phase {
    pub fn is_final(self) -> bool {
        matches!(self, Phase::Serving | Phase::Failed | Phase::Refused)
    }
}

/// What the old process tells `pill-router upgrade`, rewritten per phase.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub nonce: String,
    pub phase: Option<Phase>,
    pub old_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    /// Milliseconds from the start of the handover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Status {
    pub fn read(data_dir: &Path, nonce: &str) -> Option<Status> {
        let text = std::fs::read_to_string(status_path(data_dir, nonce)).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// Writes [`Status`] for one request (nothing without a request: a
/// `systemctl reload` reports to the log only).
pub struct StatusWriter {
    data_dir: PathBuf,
    status: Status,
    enabled: bool,
}

impl StatusWriter {
    pub fn new(data_dir: &Path, request: Option<&Request>) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            status: Status {
                nonce: request.map(|r| r.nonce.clone()).unwrap_or_default(),
                old_pid: std::process::id(),
                ..Status::default()
            },
            enabled: request.is_some(),
        }
    }

    pub fn update(&mut self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status);
        if !self.enabled {
            return;
        }
        let path = status_path(&self.data_dir, &self.status.nonce);
        let Ok(body) = serde_json::to_vec(&self.status) else {
            return;
        };
        if let Err(e) = pill_router_core::layout::write_private_file(&path, &body) {
            tracing::warn!(path = %path.display(), error = %e, "upgrade: could not write the status file");
        }
    }

    /// Final answer: refused before anything started.
    pub fn refuse(&mut self, why: &str) {
        self.update(|s| {
            s.phase = Some(Phase::Refused);
            s.error = Some(why.to_string());
        });
    }
}

/// Answer every pending request: refused, because one already runs.
pub fn refuse_pending(data_dir: &Path) {
    for r in Request::take_pending(data_dir) {
        StatusWriter::new(data_dir, Some(&r)).refuse("an upgrade is already running");
    }
}

/// Remove upgrade status and request files older than a day (left by an
/// `upgrade` command that was interrupted before it read its answer).
pub fn sweep_stale_status_files(data_dir: &Path) {
    let private = pill_router_core::layout::DataLayout::of(data_dir).private;
    let Ok(entries) = std::fs::read_dir(&private) else {
        return;
    };
    let day = Duration::from_secs(24 * 3600);
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("upgrade-")
            && (name.ends_with(".status") || name.ends_with(".request")))
        {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age > day);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// `/proc/<pid>/cgroup` (this process's with `None`). Debug builds take
/// [`TEST_CGROUP_ENV`] instead when it is set.
pub fn read_cgroup(pid: Option<u32>) -> Option<String> {
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os(TEST_CGROUP_ENV) {
        return Some(v.to_string_lossy().into_owned());
    }
    let path = match pid {
        Some(p) => format!("/proc/{p}/cgroup"),
        None => "/proc/self/cgroup".to_string(),
    };
    std::fs::read_to_string(path).ok()
}

/// `(unit, is a user unit)` from `/proc/<pid>/cgroup` text: the systemd
/// service the process runs in, if any.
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

/// How this process is supervised, as far as a hot swap cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Supervisor {
    /// No service manager (a shell, a test, a plain supervisor).
    None,
    /// systemd; `notify` when the unit is `Type=notify` (it can follow the
    /// main PID to the new process).
    Systemd { notify: bool },
    /// launchd (macOS service): it would restart the old job when it exits.
    Launchd,
    /// A container's main process: the container ends with it.
    Container,
}

/// What [`Supervisor::decide`] looks at.
#[derive(Debug, Clone, Default)]
pub struct SupervisorFacts {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub in_container: bool,
    pub notify_socket: bool,
    pub invocation_id: bool,
    pub systemd_exec_pid: Option<String>,
    pub xpc_service_name: Option<String>,
    /// `/proc/self/cgroup`.
    pub cgroup: Option<String>,
}

impl Supervisor {
    /// Look at this process. Everything looked at is inherited by a process
    /// a handover starts, so each generation sees the same supervisor.
    pub fn detect() -> Supervisor {
        let env = |k: &str| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(|v| v.to_string_lossy().into_owned())
        };
        #[cfg(unix)]
        let ppid = rustix::process::getppid().map(|p| p.as_raw_nonzero().get() as u32);
        #[cfg(not(unix))]
        let ppid: Option<u32> = None;
        Supervisor::decide(&SupervisorFacts {
            pid: std::process::id(),
            ppid,
            in_container: Path::new("/.dockerenv").exists()
                || Path::new("/run/.containerenv").exists(),
            notify_socket: env("NOTIFY_SOCKET").is_some(),
            invocation_id: env("INVOCATION_ID").is_some(),
            systemd_exec_pid: env("SYSTEMD_EXEC_PID"),
            xpc_service_name: env("XPC_SERVICE_NAME"),
            cgroup: read_cgroup(None),
        })
    }

    /// The supervisor `facts` describe. When unsure it leans to a
    /// supervisor that refuses: a refused swap is safe, a wrongly allowed
    /// one ends in an outage.
    pub fn decide(f: &SupervisorFacts) -> Supervisor {
        // The container's main process: the container ends with it.
        if f.pid == 1 {
            return Supervisor::Container;
        }
        let service = f.cgroup.as_deref().and_then(unit_from_cgroup).is_some();
        // A systemd service (also under systemd as a container's init):
        // with a notify socket systemd follows the main PID of a
        // `Type=notify` unit; without one it would stop the unit when its
        // main process exits (also user units and systemd < 248, which sets
        // no `SYSTEMD_EXEC_PID`).
        if service {
            return Supervisor::Systemd {
                notify: f.notify_socket,
            };
        }
        // Started by a container's init shim (`--init`): the container ends
        // with the old process, even when the container engine passed a
        // notify socket (Podman `--sdnotify=container`).
        if f.in_container && f.ppid == Some(1) {
            return Supervisor::Container;
        }
        if f.notify_socket {
            return Supervisor::Systemd { notify: true };
        }
        // `INVOCATION_ID` alone also reaches shells a desktop's services
        // start: only the process systemd itself started counts.
        if f.invocation_id {
            let main = match &f.systemd_exec_pid {
                Some(v) => v.parse::<u32>().ok() == Some(f.pid),
                None => f.ppid == Some(1),
            };
            if main {
                return Supervisor::Systemd { notify: false };
            }
        }
        // launchd names the job; terminal sessions carry `0` or an
        // `application.*` name.
        if f.xpc_service_name
            .as_deref()
            .is_some_and(|v| v != "0" && !v.starts_with("application."))
        {
            return Supervisor::Launchd;
        }
        Supervisor::None
    }

    /// Why a hot swap cannot run under this supervisor, if it cannot.
    pub fn refusal(self) -> Option<&'static str> {
        match self {
            Supervisor::None | Supervisor::Systemd { notify: true } => None,
            Supervisor::Systemd { notify: false } => Some(
                "the router runs in a systemd service without a notify socket (not Type=notify, or a systemd too old to say), so systemd would stop the new process when the old one exits; reinstall the unit with `pill-router service install` (or add Type=notify and NotifyAccess=all), or run `pill-router upgrade --hard`",
            ),
            Supervisor::Launchd => Some(
                "hot swap is not supported under launchd (it restarts the job when the old process exits); run `pill-router upgrade --hard`",
            ),
            Supervisor::Container => Some(
                "hot swap is not supported inside a container (the container ends with its main process); restart the container, or run `pill-router upgrade --hard`",
            ),
        }
    }
}

/// Send a systemd notification (`READY=1`, `MAINPID=…`) when started by
/// systemd with `NOTIFY_SOCKET`. Best effort: a failure is logged.
pub fn sd_notify(state: &str) {
    #[cfg(unix)]
    {
        let Some(path) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) else {
            return;
        };
        if let Err(e) = send_notify(&path, state) {
            tracing::warn!(error = %e, "could not notify systemd");
        }
    }
    #[cfg(not(unix))]
    let _ = state;
}

#[cfg(unix)]
fn send_notify(path: &std::ffi::OsStr, state: &str) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;
    let sock = UnixDatagram::unbound()?;
    let bytes = path.as_bytes();
    if let Some(name) = bytes.strip_prefix(b"@") {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            #[cfg(target_os = "android")]
            use std::os::android::net::SocketAddrExt;
            #[cfg(target_os = "linux")]
            use std::os::linux::net::SocketAddrExt;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name)?;
            sock.send_to_addr(state.as_bytes(), &addr)?;
            return Ok(());
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = name;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "abstract notify socket",
            ));
        }
    }
    sock.send_to(state.as_bytes(), Path::new(path))?;
    Ok(())
}

/// Send `BARRIER=1` with the write end of a new pipe; the read end sees EOF
/// once systemd (or whoever reads the socket) has let the write end go.
#[cfg(target_os = "linux")]
fn send_barrier(path: &std::ffi::OsStr) -> std::io::Result<std::os::fd::OwnedFd> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix};
    use std::mem::MaybeUninit;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt;
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let sock = std::os::unix::net::UnixDatagram::unbound()?;
    let addr = match path.as_bytes().strip_prefix(b"@") {
        Some(name) => SocketAddrUnix::new_abstract_name(name)?,
        None => SocketAddrUnix::new(path)?,
    };
    {
        let fds = [write.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !control.push(SendAncillaryMessage::ScmRights(&fds)) {
            return Err(std::io::Error::other("no room for the barrier descriptor"));
        }
        rustix::net::sendmsg_addr(
            &sock,
            &addr,
            &[std::io::IoSlice::new(b"BARRIER=1")],
            &mut control,
            SendFlags::empty(),
        )?;
    }
    drop(write);
    Ok(read)
}

#[cfg(target_os = "linux")]
async fn wait_closed(read: std::os::fd::OwnedFd, timeout: Duration) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut rx = tokio::net::unix::pipe::Receiver::from_owned_fd(read)?;
    let mut buf = [0u8; 16];
    tokio::time::timeout(timeout, async {
        while rx.read(&mut buf).await? > 0 {}
        Ok::<_, std::io::Error>(())
    })
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("no answer within {} s", timeout.as_secs()),
        )
    })?
}

/// Make `pid` the service manager's main process (`MAINPID=`) and wait
/// until systemd has taken it (`BARRIER=1`). `Ok` once confirmed, or without
/// a notify socket; the error says what failed.
pub async fn hand_main_pid(pid: u32) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(path) = std::env::var_os("NOTIFY_SOCKET").filter(|v| !v.is_empty()) {
        return hand_main_pid_via(&path, pid, BARRIER_WAIT).await;
    }
    let _ = pid;
    Ok(())
}

#[cfg(unix)]
async fn hand_main_pid_via(path: &std::ffi::OsStr, pid: u32, wait: Duration) -> Result<(), String> {
    send_notify(path, &format!("MAINPID={pid}"))
        .map_err(|e| format!("sending MAINPID={pid}: {e}"))?;
    #[cfg(target_os = "linux")]
    {
        let read = send_barrier(path).map_err(|e| format!("sending BARRIER=1: {e}"))?;
        wait_closed(read, wait)
            .await
            .map_err(|e| format!("waiting for BARRIER=1: {e}"))?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = wait;
    Ok(())
}

/// After the commit, while the old process drains, the new process is still
/// its child, so systemd cannot see it die. Whether the new process's exit
/// `status` means the old one must end the service's turn: a signal or a
/// non-zero code with no stop under way (`stopping`). Then the old process
/// takes the main PID back and exits non-zero, and the service manager
/// restarts the router. A clean exit (0: it stopped, or finished a hot swap
/// of its own) or any exit during a stop changes nothing: the drain goes on.
/// `Some` names the status for the log.
pub fn crashed_while_draining(status: &std::process::ExitStatus, stopping: bool) -> Option<String> {
    (!stopping && !status.success()).then(|| status.to_string())
}

/// Whether this process runs in a systemd service, where a main PID systemd
/// has not confirmed must never be committed to: the service would stop
/// with the old process.
pub fn in_systemd_service() -> bool {
    read_cgroup(None)
        .as_deref()
        .and_then(unit_from_cgroup)
        .is_some()
}

/// How to start this binary again: the path it was started by (the
/// service's `ExecStart` path, not `/proc/self/exe`, which still names the
/// replaced file) and the same arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecPlan {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl ExecPlan {
    /// From this process's arguments (captured at start, before any
    /// directory change).
    pub fn current() -> anyhow::Result<ExecPlan> {
        let mut argv = std::env::args_os();
        let argv0 = argv
            .next()
            .ok_or_else(|| anyhow::anyhow!("no program name in the arguments"))?;
        let program = resolve_program(
            Path::new(&argv0),
            std::env::var_os("PATH").as_deref(),
            &std::env::current_dir()?,
        )?;
        Ok(ExecPlan {
            program,
            args: argv.collect(),
        })
    }
}

/// `argv0` as an absolute path: a bare name is looked up on `path`, a
/// relative path is taken from `cwd`.
pub fn resolve_program(
    argv0: &Path,
    path: Option<&std::ffi::OsStr>,
    cwd: &Path,
) -> anyhow::Result<PathBuf> {
    if argv0.components().count() == 1 && !argv0.is_absolute() {
        let name = argv0.to_string_lossy();
        return pill_router_core::config::find_on_path(&name, path)
            .ok_or_else(|| anyhow::anyhow!("`{name}` is not on PATH"));
    }
    Ok(if argv0.is_absolute() {
        argv0.to_path_buf()
    } else {
        cwd.join(argv0)
    })
}

/// One message on the control channel (one line each).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// New → old: checks passed.
    Ready,
    /// Old → new: not accepting, lock released.
    Released,
    /// New → old: bootstrapped, waiting for `commit`.
    Prepared,
    /// Old → new: go ahead (the main PID is yours).
    Commit,
    /// Old → new: give up and exit.
    Abort,
    /// New → old: accepting.
    Serving,
    Error(String),
}

impl Msg {
    fn encode(&self) -> String {
        match self {
            Msg::Ready => "ready\n".into(),
            Msg::Released => "released\n".into(),
            Msg::Prepared => "prepared\n".into(),
            Msg::Commit => "commit\n".into(),
            Msg::Abort => "abort\n".into(),
            Msg::Serving => "serving\n".into(),
            // One line: the text may not carry its own newlines.
            Msg::Error(e) => format!("error {}\n", e.replace(['\n', '\r'], " ")),
        }
    }

    fn decode(line: &str) -> Option<Msg> {
        let line = line.trim_end_matches(['\n', '\r']);
        match line {
            "ready" => Some(Msg::Ready),
            "released" => Some(Msg::Released),
            "prepared" => Some(Msg::Prepared),
            "commit" => Some(Msg::Commit),
            "abort" => Some(Msg::Abort),
            "serving" => Some(Msg::Serving),
            _ => line
                .strip_prefix("error ")
                .map(|e| Msg::Error(e.to_string())),
        }
    }
}

/// The control channel between the old and the new process.
#[cfg(unix)]
pub struct Control {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

#[cfg(unix)]
impl Control {
    pub fn from_std(stream: std::os::unix::net::UnixStream) -> std::io::Result<Control> {
        stream.set_nonblocking(true)?;
        let (r, w) = tokio::net::UnixStream::from_std(stream)?.into_split();
        Ok(Control {
            reader: BufReader::new(r),
            writer: w,
        })
    }

    /// A connected pair (tests).
    pub fn pair() -> std::io::Result<(Control, Control)> {
        let (a, b) = std::os::unix::net::UnixStream::pair()?;
        Ok((Control::from_std(a)?, Control::from_std(b)?))
    }

    pub async fn send(&mut self, msg: &Msg) -> std::io::Result<()> {
        self.writer.write_all(msg.encode().as_bytes()).await?;
        self.writer.flush().await
    }

    /// The next message; `None` once the other side is gone. Unknown lines
    /// are skipped.
    pub async fn recv(&mut self) -> std::io::Result<Option<Msg>> {
        loop {
            let mut line = String::new();
            if self.reader.read_line(&mut line).await? == 0 {
                return Ok(None);
            }
            if let Some(m) = Msg::decode(&line) {
                return Ok(Some(m));
            }
        }
    }
}

/// The new process's side of a handover.
#[cfg(unix)]
pub struct Incoming {
    control: Control,
    pub old_pid: u32,
}

#[cfg(unix)]
impl Incoming {
    /// In a process started by a handover: take the control channel from
    /// stdin (stdin becomes `/dev/null`, so nothing this process starts
    /// inherits the channel). `None` on a normal start.
    pub fn from_env() -> anyhow::Result<Option<Incoming>> {
        use std::os::fd::AsFd;
        let Some(v) = std::env::var_os(UPGRADE_FROM_ENV).filter(|v| !v.is_empty()) else {
            return Ok(None);
        };
        let old_pid: u32 = v
            .to_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("{UPGRADE_FROM_ENV} is not a process id"))?;
        let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
        let stream = std::os::unix::net::UnixStream::from(fd);
        // Anything but the socket pair the old process made is refused.
        stream.peer_addr().map_err(|e| {
            anyhow::anyhow!("{UPGRADE_FROM_ENV} is set but stdin is not the handover channel: {e}")
        })?;
        let null = std::fs::File::open("/dev/null")?;
        rustix::stdio::dup2_stdin(&null)?;
        Ok(Some(Incoming {
            control: Control::from_std(stream)?,
            old_pid,
        }))
    }

    pub fn new(control: Control, old_pid: u32) -> Incoming {
        Incoming { control, old_pid }
    }

    /// Report a failure to the old process (best effort).
    pub async fn fail(mut self, e: &anyhow::Error) {
        let _ = self.control.send(&Msg::Error(format!("{e:#}"))).await;
    }

    /// Say `ready` and wait until the old process has let the data-dir lock
    /// go. Fails when it aborts, goes away or says anything else.
    pub async fn ready_then_wait_released(&mut self) -> anyhow::Result<()> {
        self.control.send(&Msg::Ready).await?;
        self.expect(Msg::Released).await
    }

    /// Say `prepared` and wait for `commit`: only then may this process
    /// accept, record its files and tell systemd it is ready.
    pub async fn prepared_then_wait_commit(&mut self) -> anyhow::Result<()> {
        self.control.send(&Msg::Prepared).await?;
        self.expect(Msg::Commit).await
    }

    async fn expect(&mut self, want: Msg) -> anyhow::Result<()> {
        match self.control.recv().await? {
            Some(m) if m == want => Ok(()),
            Some(Msg::Abort) => anyhow::bail!("the old process aborted the upgrade"),
            Some(Msg::Error(e)) => anyhow::bail!("the old process aborted the upgrade: {e}"),
            Some(other) => anyhow::bail!("unexpected handover message {other:?}"),
            None => anyhow::bail!("the old process closed the handover channel"),
        }
    }

    /// Say `serving`: the handover is complete.
    pub async fn serving(mut self) -> anyhow::Result<()> {
        self.control.send(&Msg::Serving).await?;
        Ok(())
    }
}

/// Debug builds only: wait [`TEST_PREPARE_DELAY_ENV`] milliseconds (tests
/// make a handover miss its deadline between `released` and `prepared`).
pub async fn test_prepare_delay() {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(TEST_PREPARE_DELAY_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        tracing::warn!(ms, "test hook: holding the bootstrap");
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// Debug builds only: wait until the file [`TEST_PREPARE_GATE_ENV`] names is
/// there. Fails if it does not come.
pub async fn test_prepare_gate() -> anyhow::Result<()> {
    #[cfg(debug_assertions)]
    if let Some(gate) = std::env::var_os(TEST_PREPARE_GATE_ENV).map(PathBuf::from) {
        tracing::warn!(gate = %gate.display(), "test hook: holding the bootstrap");
        let opened = async {
            while !gate.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(TEST_PREPARE_GATE_WAIT, opened)
            .await
            .map_err(|_| anyhow::anyhow!("test hook: nobody opened the gate"))?;
    }
    Ok(())
}

/// Debug builds only: wait [`TEST_EXIT_DELAY_ENV`] milliseconds after the
/// old process drained, before it exits.
pub async fn test_exit_delay() {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var(TEST_EXIT_DELAY_ENV)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        tracing::warn!(ms, "test hook: holding the exit");
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
}

/// The new process as the old one sees it.
pub trait NewProcess {
    /// Resolves when it has exited, describing how.
    fn exited(&mut self) -> impl std::future::Future<Output = String> + Send;
    /// Stop it and wait until it has exited.
    fn stop(&mut self) -> impl std::future::Future<Output = ()> + Send;
}

/// What the old process does at each turn of a handover.
pub trait Handover {
    /// The new process is ready, and nothing is let go of yet. An error stops
    /// the handover here.
    fn check(&mut self) -> Result<(), String>;
    /// Stop accepting (the socket stays open; open connections are still
    /// served), stop background work, flush, release the data-dir lock.
    fn release(&mut self) -> impl std::future::Future<Output = ()> + Send;
    /// The new process is prepared: hand it the service manager's main PID
    /// and start draining (responses close their connections). An error
    /// (systemd did not confirm the main PID where it must) stops the
    /// handover before the new process is told to go.
    fn commit(
        &mut self,
        new_pid: u32,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
    /// Undo [`Handover::release`] (and [`Handover::commit`] when
    /// `committed`: the main PID comes back, draining stops) after a
    /// failure: take the lock back and rewrite this process's files; unless
    /// `stopping` (a shutdown follows), restart background work and accept
    /// again, before waiting for the main PID to come back.
    fn resume(
        &mut self,
        committed: bool,
        stopping: bool,
    ) -> impl std::future::Future<Output = ()> + Send;
}

/// How a handover ended for the old process.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The new process serves; the old one drains and exits.
    Serving,
    /// The old process serves on (or shuts down, when `stopping`).
    Failed {
        error: String,
        released: bool,
        committed: bool,
        stopping: bool,
    },
}

/// Run the old process's side of a handover until `serving` or a failure.
/// The new process must be prepared within `timeout` of the start; `stop`
/// turning true (a SIGTERM) before `commit` aborts. Each phase is logged
/// and passed to `status`. On a failure the new process is stopped (and has
/// exited) before the old one resumes.
#[cfg(unix)]
pub async fn coordinate<P: NewProcess, H: Handover>(
    control: &mut Control,
    child: &mut P,
    child_pid: u32,
    hooks: &mut H,
    timeout: Duration,
    status: &mut StatusWriter,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Outcome {
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + timeout;
    let ms = |since: Instant| since.elapsed().as_millis() as u64;
    let old_pid = std::process::id();
    let fail = Failure {
        child_pid,
        start,
        stop: stop.clone(),
    };

    // a. The new process checks itself.
    let waited = wait_for(
        control,
        child,
        Some((deadline, timeout)),
        Some(&mut *stop),
        Msg::Ready,
        "ready",
    )
    .await;
    if let Err(error) = waited {
        let _ = control.send(&Msg::Abort).await;
        child.stop().await;
        return fail.outcome(status, error, false, false);
    }
    let ready_ms = ms(start);
    tracing::info!(
        old_pid,
        new_pid = child_pid,
        ms = ready_ms,
        "upgrade: child ready"
    );
    status.update(|s| {
        s.phase = Some(Phase::Ready);
        s.ready_ms = Some(ready_ms);
    });

    if let Err(error) = hooks.check() {
        let _ = control.send(&Msg::Abort).await;
        child.stop().await;
        return fail.outcome(status, error, false, false);
    }

    // b. Stop accepting and let the lock go.
    hooks.release().await;
    if let Err(e) = control.send(&Msg::Released).await {
        child.stop().await;
        hooks.resume(false, fail.stopping()).await;
        return fail.outcome(
            status,
            format!("could not reach the new process: {e}"),
            true,
            false,
        );
    }
    let released_ms = ms(start);
    tracing::info!(
        old_pid,
        new_pid = child_pid,
        ms = released_ms,
        phase_ms = released_ms - ready_ms,
        "upgrade: released"
    );
    status.update(|s| {
        s.phase = Some(Phase::Released);
        s.released_ms = Some(released_ms);
    });

    // c. The new process bootstraps; it commits only within the deadline
    //    and while no stop was asked for.
    let mut waited = wait_for(
        control,
        child,
        Some((deadline, timeout)),
        Some(&mut *stop),
        Msg::Prepared,
        "prepared",
    )
    .await;
    if waited.is_ok() {
        if fail.stopping() {
            waited = Err(STOPPING.to_string());
        } else if tokio::time::Instant::now() >= deadline {
            waited = Err(format!(
                "the new process was not prepared within {} s",
                timeout.as_secs()
            ));
        }
    }
    if let Err(error) = waited {
        let _ = control.send(&Msg::Abort).await;
        child.stop().await;
        hooks.resume(false, fail.stopping()).await;
        return fail.outcome(status, error, true, false);
    }
    let prepared_ms = ms(start);
    tracing::info!(
        old_pid,
        new_pid = child_pid,
        ms = prepared_ms,
        phase_ms = prepared_ms - released_ms,
        "upgrade: child prepared; committing"
    );
    status.update(|s| {
        s.phase = Some(Phase::Prepared);
        s.prepared_ms = Some(prepared_ms);
    });

    // d. Commit: the main PID moves first (confirmed), then the new process
    //    may go.
    if let Err(error) = hooks.commit(child_pid).await {
        let _ = control.send(&Msg::Abort).await;
        child.stop().await;
        hooks.resume(true, fail.stopping()).await;
        return fail.outcome(status, error, true, false);
    }
    if let Err(e) = control.send(&Msg::Commit).await {
        child.stop().await;
        hooks.resume(true, fail.stopping()).await;
        return fail.outcome(
            status,
            format!("could not reach the new process: {e}"),
            true,
            true,
        );
    }

    // e. Past the commit nothing aborts: it serves, or it died.
    let waited = wait_for(control, child, None, None, Msg::Serving, "serving").await;
    if let Err(error) = waited {
        child.stop().await;
        hooks.resume(true, fail.stopping()).await;
        return fail.outcome(status, error, true, true);
    }
    let serving_ms = ms(start);
    tracing::info!(
        old_pid,
        new_pid = child_pid,
        ms = serving_ms,
        phase_ms = serving_ms - prepared_ms,
        ready_to_serving_ms = serving_ms - ready_ms,
        "upgrade: serving"
    );
    status.update(|s| {
        s.phase = Some(Phase::Serving);
        s.serving_ms = Some(serving_ms);
    });
    Outcome::Serving
}

#[cfg(unix)]
const STOPPING: &str = "the router was asked to stop during the upgrade";

/// What a failed handover reports.
#[cfg(unix)]
struct Failure {
    child_pid: u32,
    start: Instant,
    stop: tokio::sync::watch::Receiver<bool>,
}

#[cfg(unix)]
impl Failure {
    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }

    fn outcome(
        &self,
        status: &mut StatusWriter,
        error: String,
        released: bool,
        committed: bool,
    ) -> Outcome {
        let stopping = self.stopping();
        tracing::warn!(
            old_pid = std::process::id(),
            new_pid = self.child_pid,
            ms = self.start.elapsed().as_millis() as u64,
            released,
            committed,
            error = %error,
            "upgrade: rolled back; {}",
            if stopping {
                "this process shuts down as asked"
            } else {
                "this process keeps serving"
            }
        );
        status.update(|s| {
            s.phase = Some(Phase::Failed);
            s.error = Some(error.clone());
        });
        Outcome::Failed {
            error,
            released,
            committed,
            stopping,
        }
    }
}

#[cfg(unix)]
async fn wait_for<P: NewProcess>(
    control: &mut Control,
    child: &mut P,
    deadline: Option<(tokio::time::Instant, Duration)>,
    stop: Option<&mut tokio::sync::watch::Receiver<bool>>,
    want: Msg,
    what: &str,
) -> Result<(), String> {
    let timed_out = async {
        match deadline {
            Some((at, _)) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    };
    let stopped = async {
        // A dropped sender never asks.
        if let Some(s) = stop
            && s.wait_for(|v| *v).await.is_ok()
        {
            return;
        }
        std::future::pending::<()>().await
    };
    tokio::select! {
        // A message already sent wins over the exit that follows it.
        biased;
        m = control.recv() => match m {
            Ok(Some(m)) if m == want => Ok(()),
            Ok(Some(Msg::Error(e))) => Err(format!("the new process failed: {e}")),
            Ok(Some(other)) => Err(format!("unexpected handover message {other:?}")),
            // The channel closes when the process exits: say how.
            Ok(None) | Err(_) => {
                let how = tokio::time::timeout(Duration::from_secs(5), child.exited())
                    .await
                    .unwrap_or_else(|_| "closed the handover channel".into());
                Err(format!("the new process exited before it was {what}: {how}"))
            }
        },
        how = child.exited() => Err(format!("the new process exited before it was {what}: {how}")),
        _ = stopped => Err(STOPPING.to_string()),
        _ = timed_out => Err(format!(
            "the new process was not {what} within {} s",
            deadline.map(|(_, t)| t.as_secs()).unwrap_or_default()
        )),
    }
}

/// A new process started by [`spawn`].
#[cfg(unix)]
pub struct Spawned {
    pub child: tokio::process::Child,
    pub pid: u32,
    pub control: Control,
}

#[cfg(unix)]
impl NewProcess for tokio::process::Child {
    async fn exited(&mut self) -> String {
        match self.wait().await {
            Ok(s) => s.to_string(),
            Err(e) => format!("unknown ({e})"),
        }
    }

    async fn stop(&mut self) {
        if matches!(self.try_wait(), Ok(Some(_))) {
            return;
        }
        // SIGTERM first (it may hold the lock or log something useful),
        // then SIGKILL.
        if let Some(pid) = self
            .id()
            .and_then(|p| rustix::process::Pid::from_raw(p as i32))
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
            if tokio::time::timeout(Duration::from_secs(5), self.wait())
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = self.kill().await;
    }
}

/// Start `plan` with `listener` as fd 3 (`LISTEN_FDS=1`) and the control
/// channel on its stdin. Its stdout and stderr are this process's.
#[cfg(unix)]
pub fn spawn(plan: &ExecPlan, listener: &tokio::net::TcpListener) -> anyhow::Result<Spawned> {
    use command_fds::{CommandFdExt, FdMapping};
    use std::os::fd::{AsFd, OwnedFd};
    use std::process::Stdio;

    if !plan.program.is_file() {
        anyhow::bail!("{} is not a file", plan.program.display());
    }
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    let mut cmd = std::process::Command::new(&plan.program);
    cmd.args(&plan.args)
        .env(UPGRADE_FROM_ENV, std::process::id().to_string())
        .env("LISTEN_FDS", "1")
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDNAMES")
        .env_remove("LISTEN_FDS_FIRST_FD")
        .stdin(Stdio::from(OwnedFd::from(theirs)));
    cmd.fd_mappings(vec![FdMapping {
        parent_fd: listener.as_fd().try_clone_to_owned()?,
        child_fd: 3,
    }])
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut cmd = tokio::process::Command::from(cmd);
    let child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("starting {}: {e}", plan.program.display()))?;
    let pid = child.id().unwrap_or_default();
    Ok(Spawned {
        child,
        pid,
        control: Control::from_std(ours)?,
    })
}

/// The listening socket this process was handed, if any. Call it before
/// any thread starts: taking it edits the environment. `LISTEN_FDS` counts
/// only from a hot-swap upgrade ([`UPGRADE_FROM_ENV`] set) or systemd
/// socket activation (`LISTEN_PID` is this process); a stray one is
/// ignored.
pub fn take_inherited_listener() -> anyhow::Result<Option<std::net::TcpListener>> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    if var("LISTEN_FDS").is_none() {
        return Ok(None);
    }
    let upgrade = var(UPGRADE_FROM_ENV).is_some();
    let ours = var("LISTEN_PID")
        .and_then(|v| v.to_str().and_then(|s| s.trim().parse::<u32>().ok()))
        == Some(std::process::id());
    if !upgrade && !ours {
        tracing::warn!(
            "ignoring LISTEN_FDS: it comes neither from an upgrade nor with this process's LISTEN_PID"
        );
        return Ok(None);
    }
    let mut fds = listenfd::ListenFd::from_env();
    if fds.len() == 0 {
        return Ok(None);
    }
    fds.take_tcp_listener(0)
        .map_err(|e| anyhow::anyhow!("inherited socket: {e}"))
}

/// A taken listener, ready for the runtime.
pub fn into_tokio(l: std::net::TcpListener) -> anyhow::Result<tokio::net::TcpListener> {
    l.set_nonblocking(true)?;
    Ok(tokio::net::TcpListener::from_std(l)?)
}

/// Why `want` (the configured or `--bind` address) differs from `served`,
/// the socket a hot swap keeps, if it does. Port `0` matches any port.
pub async fn bind_mismatch(want: &str, served: std::net::SocketAddr) -> Option<String> {
    let addrs: Vec<std::net::SocketAddr> = match tokio::net::lookup_host(want).await {
        Ok(a) => a.collect(),
        Err(e) => return Some(format!("cannot resolve the bind address {want}: {e}")),
    };
    let same = addrs
        .iter()
        .any(|a| a.ip() == served.ip() && (a.port() == 0 || a.port() == served.port()));
    (!same).then(|| {
        format!(
            "the config binds {want}, but the running router listens on {served}; a hot swap keeps that socket, so a bind change needs `pill-router upgrade --hard`"
        )
    })
}

/// Take the data-dir lock back after a failed handover, retrying while the
/// stopped new process lets go of it.
pub async fn relock(db: &pill_router_core::Database) {
    let until = Instant::now() + RELOCK_FOR;
    loop {
        match db.reacquire_lock() {
            Ok(()) => return,
            Err(e) if Instant::now() < until => {
                tracing::debug!(error = %e, "upgrade: lock not free yet");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => {
                tracing::error!(error = %e, "upgrade: could not take the data-dir lock back; serving without it");
                return;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use pill_router_core::Database;
    use pill_router_core::storage::DataDirLock;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn messages_round_trip_on_one_line() {
        for m in [
            Msg::Ready,
            Msg::Released,
            Msg::Prepared,
            Msg::Commit,
            Msg::Abort,
            Msg::Serving,
            Msg::Error("bad\nconfig".into()),
        ] {
            let line = m.encode();
            assert_eq!(line.matches('\n').count(), 1, "{line:?}");
            let back = Msg::decode(&line).unwrap();
            match (&m, &back) {
                (Msg::Error(_), Msg::Error(e)) => assert_eq!(e, "bad config"),
                _ => assert_eq!(m, back),
            }
        }
        assert_eq!(Msg::decode("noise\n"), None);
    }

    #[test]
    fn nonces_are_32_hex_digits() {
        assert!(valid_nonce(&uuid::Uuid::new_v4().simple().to_string()));
        for bad in [
            "",
            "../../etc/passwd",
            "ABCDEF0123456789ABCDEF0123456789",
            "abc",
        ] {
            assert!(!valid_nonce(bad), "{bad}");
        }
    }

    #[test]
    fn programs_resolve_to_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = Path::new("/srv/router");
        assert_eq!(
            resolve_program(Path::new("/opt/pill-router/bin/pill-router"), None, cwd).unwrap(),
            Path::new("/opt/pill-router/bin/pill-router")
        );
        assert_eq!(
            resolve_program(Path::new("./bin/pill-router"), None, cwd).unwrap(),
            Path::new("/srv/router/./bin/pill-router")
        );
        let bin = dir.path().join("pill-router");
        std::fs::write(&bin, "").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            resolve_program(Path::new("pill-router"), Some(&path), cwd).unwrap(),
            bin
        );
        assert!(resolve_program(Path::new("nope-not-here"), Some(&path), cwd).is_err());
    }

    fn private(dir: &Path) -> PathBuf {
        let p = dir.join("private");
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn nonce() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    /// Each `upgrade` command has its own request file: concurrent ones
    /// never overwrite each other, the oldest is served first, and the rest
    /// are answered.
    #[test]
    fn requests_are_per_nonce_taken_once_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let private = private(dir.path());
        assert!(Request::take_pending(dir.path()).is_empty());
        // Ages are measured against a fixed `now` from pinned mtimes, so a
        // stalled run or a coarse or skewed fs clock cannot change them.
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let pin = |nonce: &str, at: SystemTime| {
            std::fs::File::options()
                .write(true)
                .open(request_path(dir.path(), nonce))
                .unwrap()
                .set_modified(at)
                .unwrap();
        };
        let first = Request {
            nonce: nonce(),
            timeout_secs: 1,
        };
        let second = Request {
            nonce: nonce(),
            timeout_secs: 60,
        };
        // Written newest first: order comes from the mtimes alone.
        second.write(dir.path()).unwrap();
        pin(&second.nonce, t0 + Duration::from_secs(1));
        first.write(dir.path()).unwrap();
        pin(&first.nonce, t0);
        // A file whose body names another nonce, or a file name that is
        // not a nonce, is never used. Both are as fresh as `first`, so only
        // those checks can leave them out.
        std::fs::write(
            private.join("upgrade-x.request"),
            r#"{"nonce":"x","timeout_secs":60}"#,
        )
        .unwrap();
        pin("x", t0);
        let other = nonce();
        std::fs::write(
            request_path(dir.path(), &other),
            format!(r#"{{"nonce":"{}","timeout_secs":60}}"#, nonce()),
        )
        .unwrap();
        pin(&other, t0);

        let now = t0 + Duration::from_secs(2);
        let got = Request::take_pending_at(dir.path(), now);
        assert_eq!(got, vec![first.clone(), second.clone()]);
        assert_eq!(got[0].timeout(), Duration::from_secs(MIN_TIMEOUT_SECS));
        assert!(
            Request::take_pending_at(dir.path(), now).is_empty(),
            "taken once"
        );

        // A request its command stopped waiting for (older than its timeout
        // plus the grace) is dropped; one a second inside, or at, the limit is
        // kept. `timeout_secs: 1` is clamped, so the limit uses `timeout()`.
        let stale = Request {
            nonce: nonce(),
            timeout_secs: 1,
        };
        let limit = stale.timeout() + FOLLOW_GRACE;
        stale.write(dir.path()).unwrap();
        pin(&stale.nonce, t0);
        assert!(
            Request::take_pending_at(dir.path(), t0 + limit + Duration::from_secs(1)).is_empty()
        );
        let fresh = Request {
            nonce: nonce(),
            timeout_secs: 1,
        };
        fresh.write(dir.path()).unwrap();
        pin(&fresh.nonce, t0);
        assert_eq!(
            Request::take_pending_at(dir.path(), t0 + limit - Duration::from_secs(1)),
            vec![fresh.clone()]
        );
        // Exactly at the limit is still kept: only older is stale.
        fresh.write(dir.path()).unwrap();
        pin(&fresh.nonce, t0);
        assert_eq!(
            Request::take_pending_at(dir.path(), t0 + limit),
            vec![fresh.clone()]
        );
        // A file modified after `now` counts as age 0.
        fresh.write(dir.path()).unwrap();
        pin(&fresh.nonce, t0 + Duration::from_secs(60));
        assert_eq!(Request::take_pending_at(dir.path(), t0), vec![fresh]);

        // Refusing answers each pending request in its own status file.
        // `refuse_pending` reads the wall clock: an mtime an hour ahead is
        // age 0, so a stall before it runs cannot age these out.
        let ahead = SystemTime::now() + Duration::from_secs(3600);
        for r in [&first, &second] {
            r.write(dir.path()).unwrap();
            pin(&r.nonce, ahead);
        }
        refuse_pending(dir.path());
        for r in [&first, &second] {
            let s = Status::read(dir.path(), &r.nonce).unwrap();
            assert_eq!(s.phase, Some(Phase::Refused));
            assert!(s.error.unwrap().contains("already running"));
        }
        assert!(Request::take_pending_at(dir.path(), ahead).is_empty());
    }

    #[test]
    fn status_is_written_only_for_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let private = private(dir.path());
        let req = Request {
            nonce: nonce(),
            timeout_secs: 60,
        };
        let mut w = StatusWriter::new(dir.path(), Some(&req));
        w.update(|s| s.phase = Some(Phase::Spawned));
        let s = Status::read(dir.path(), &req.nonce).unwrap();
        assert_eq!(s.phase, Some(Phase::Spawned));
        assert_eq!(s.old_pid, std::process::id());
        let mut quiet = StatusWriter::new(dir.path(), None);
        quiet.update(|s| s.phase = Some(Phase::Failed));
        assert_eq!(std::fs::read_dir(private).unwrap().count(), 1);
    }

    #[test]
    fn supervisors_that_cannot_follow_a_new_process_refuse() {
        assert!(Supervisor::None.refusal().is_none());
        assert!(Supervisor::Systemd { notify: true }.refusal().is_none());
        for s in [
            Supervisor::Systemd { notify: false },
            Supervisor::Launchd,
            Supervisor::Container,
        ] {
            assert!(s.refusal().unwrap().contains("--hard"), "{s:?}");
        }
    }

    /// A process in a systemd service without a notify socket is refused,
    /// whatever systemd sets in the environment: a user unit, or systemd
    /// before 248 (no `SYSTEMD_EXEC_PID`, and a user unit's parent is not
    /// PID 1).
    #[test]
    fn a_service_cgroup_without_a_notify_socket_refuses() {
        let base = SupervisorFacts {
            pid: 4242,
            ppid: Some(1000),
            ..SupervisorFacts::default()
        };
        let in_cgroup = |cg: &str| SupervisorFacts {
            cgroup: Some(cg.to_string()),
            ..base.clone()
        };
        let user_unit =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/pill-router.service\n";
        let system_unit = "0::/system.slice/pill-router.service\n";
        let v1 = "12:pids:/\n1:name=systemd:/system.slice/router.service\n";
        for cg in [user_unit, system_unit, v1] {
            let s = Supervisor::decide(&in_cgroup(cg));
            assert_eq!(s, Supervisor::Systemd { notify: false }, "{cg}");
            assert!(s.refusal().is_some());
            // With a notify socket the same unit can follow the new process.
            let notify = SupervisorFacts {
                notify_socket: true,
                ..in_cgroup(cg)
            };
            assert_eq!(
                Supervisor::decide(&notify),
                Supervisor::Systemd { notify: true }
            );
        }
        // A shell in a login session or a terminal's scope is no service.
        for cg in [
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-term.slice/vte-spawn-1.scope\n",
            "0::/\n",
        ] {
            assert_eq!(Supervisor::decide(&in_cgroup(cg)), Supervisor::None, "{cg}");
        }
        assert_eq!(Supervisor::decide(&base), Supervisor::None);
        // The older environment-only signals still count.
        let exec_pid = SupervisorFacts {
            invocation_id: true,
            systemd_exec_pid: Some("4242".into()),
            ..base.clone()
        };
        assert_eq!(
            Supervisor::decide(&exec_pid),
            Supervisor::Systemd { notify: false }
        );
        // A container's init shim started it: the container ends with it.
        let shim = SupervisorFacts {
            in_container: true,
            ppid: Some(1),
            cgroup: Some("0::/\n".into()),
            ..base.clone()
        };
        assert_eq!(Supervisor::decide(&shim), Supervisor::Container);
        // systemd as the container's init, running a `Type=notify` unit.
        let systemd_in_container = SupervisorFacts {
            notify_socket: true,
            cgroup: Some(system_unit.into()),
            ..shim.clone()
        };
        assert_eq!(
            Supervisor::decide(&systemd_in_container),
            Supervisor::Systemd { notify: true }
        );
        // Podman `--sdnotify=container` with `--init`: a notify socket, but
        // no service; the container ends with the old process.
        let podman = SupervisorFacts {
            notify_socket: true,
            ..shim.clone()
        };
        assert_eq!(Supervisor::decide(&podman), Supervisor::Container);
        // A notify socket outside any container or service still counts.
        let notify_only = SupervisorFacts {
            notify_socket: true,
            cgroup: Some("0::/\n".into()),
            ..base.clone()
        };
        assert_eq!(
            Supervisor::decide(&notify_only),
            Supervisor::Systemd { notify: true }
        );
        let main_of_container = SupervisorFacts {
            pid: 1,
            notify_socket: true,
            ..base.clone()
        };
        assert_eq!(
            Supervisor::decide(&main_of_container),
            Supervisor::Container
        );
        let launchd = SupervisorFacts {
            xpc_service_name: Some("dev.pill.router".into()),
            ..base.clone()
        };
        assert_eq!(Supervisor::decide(&launchd), Supervisor::Launchd);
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
        assert_eq!(
            unit_from_cgroup("0::/user.slice/user-1000.slice/session-3.scope\n"),
            None
        );
        assert_eq!(unit_from_cgroup("0::/\n"), None);
    }

    #[tokio::test]
    async fn a_bind_change_is_a_mismatch_with_the_kept_socket() {
        let served: std::net::SocketAddr = "0.0.0.0:8317".parse().unwrap();
        let err = bind_mismatch("127.0.0.1:8317", served).await.unwrap();
        assert!(err.contains("--hard"), "{err}");
        assert!(err.contains("0.0.0.0:8317"), "{err}");
        assert!(bind_mismatch("0.0.0.0:8317", served).await.is_none());
        // Port 0 asks for any port.
        assert!(bind_mismatch("0.0.0.0:0", served).await.is_none());
        assert!(bind_mismatch("0.0.0.0:9000", served).await.is_some());
        let loopback: std::net::SocketAddr = "127.0.0.1:41000".parse().unwrap();
        assert!(bind_mismatch("127.0.0.1:0", loopback).await.is_none());
        assert!(bind_mismatch("0.0.0.0:41000", loopback).await.is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sd_notify_reaches_a_path_and_an_abstract_socket() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::UnixDatagram;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let rx = UnixDatagram::bind(&path).unwrap();
        send_notify(path.as_os_str(), "READY=1").unwrap();
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");

        let name = format!("pill-router-test-{}", uuid::Uuid::new_v4().simple());
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let rx = UnixDatagram::bind_addr(&addr).unwrap();
        send_notify(
            std::ffi::OsStr::new(&format!("@{name}")),
            "MAINPID=7\nREADY=1",
        )
        .unwrap();
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"MAINPID=7\nREADY=1");
    }

    /// `BARRIER=1` carries a pipe: it is done once the reader has taken the
    /// message (and with it the descriptor), not before.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_barrier_waits_until_the_notification_is_read() {
        use std::os::unix::net::UnixDatagram;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let rx = UnixDatagram::bind(&path).unwrap();
        let read = send_barrier(path.as_os_str()).unwrap();
        // Nobody read it yet: no answer.
        let err = wait_closed(read, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"BARRIER=1");

        let read = send_barrier(path.as_os_str()).unwrap();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut buf = [0u8; 64];
            rx.recv(&mut buf).unwrap()
        });
        wait_closed(read, Duration::from_secs(5)).await.unwrap();
        assert_eq!(reader.join().unwrap(), 9);
    }

    /// A notify socket nobody reads (a stuck or gone systemd): the main PID
    /// is never confirmed, and the handover must not take it as given.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unconfirmed_main_pid_is_an_error() {
        use std::os::unix::net::UnixDatagram;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let rx = UnixDatagram::bind(&path).unwrap();
        let err = hand_main_pid_via(path.as_os_str(), 4242, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(err.contains("BARRIER=1"), "{err}");
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"MAINPID=4242");
        drop(rx);
        // No socket at all: the send itself fails. A path that never held
        // one (a closed socket that still queues a passed descriptor can
        // outlive its close for a moment).
        let missing = dir.path().join("missing");
        let err = hand_main_pid_via(missing.as_os_str(), 4242, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(err.contains("MAINPID=4242"), "{err}");
        // A reader that answers: confirmed.
        let rx = {
            std::fs::remove_file(&path).ok();
            UnixDatagram::bind(&path).unwrap()
        };
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let a = rx.recv(&mut buf).unwrap();
            let b = rx.recv(&mut buf).unwrap();
            (a, b)
        });
        hand_main_pid_via(path.as_os_str(), 4242, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(reader.join().unwrap(), (12, 9));
    }

    /// A commit refused (the main PID unconfirmed inside a service): the
    /// new process is told to abort and never commits; the old one takes
    /// back the lock, the main PID and its connections.
    #[tokio::test]
    async fn an_unconfirmed_main_pid_aborts_before_commit() {
        let (dir, mut hooks, log) = setup();
        hooks.refuse_commit = Some("systemd did not confirm the new main process".into());
        let (mut ours, theirs) = Control::pair().unwrap();
        let data = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let mut incoming = Incoming::new(theirs, 1);
            incoming.ready_then_wait_released().await.unwrap();
            let db = Database::open(&data).unwrap();
            let r = incoming.prepared_then_wait_commit().await;
            assert!(
                r.unwrap_err().to_string().contains("aborted"),
                "went on without a confirmed main PID"
            );
            drop(db);
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: Arc::new(AtomicUsize::new(0)),
        };
        let (_tx, mut stop) = never_stop();
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
            &mut stop,
        )
        .await;
        match out {
            Outcome::Failed {
                error,
                released,
                committed,
                stopping,
            } => {
                assert!(error.contains("did not confirm"), "{error}");
                assert!(released && !committed && !stopping);
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(
            *log.lock(),
            strings(&["release", "commit 2", "resume committed"])
        );
        assert!(hooks.db.holds_lock());
    }

    /// A stand-in new process: runs `script` against its end of the channel.
    struct FakeChild {
        done: Option<tokio::task::JoinHandle<()>>,
        stopped: Arc<AtomicUsize>,
    }

    impl NewProcess for FakeChild {
        async fn exited(&mut self) -> String {
            match self.done.as_mut() {
                Some(h) => {
                    let _ = h.await;
                    self.done = None;
                    "exit status: 1".into()
                }
                None => "exit status: 1".into(),
            }
        }
        async fn stop(&mut self) {
            self.stopped.fetch_add(1, Ordering::SeqCst);
            // As SIGTERM then SIGKILL: a moment to finish, then cut off.
            if let Some(mut h) = self.done.take()
                && tokio::time::timeout(Duration::from_millis(200), &mut h)
                    .await
                    .is_err()
            {
                h.abort();
                let _ = h.await;
            }
        }
    }

    type Log = Arc<parking_lot::Mutex<Vec<String>>>;

    /// The old process's hooks against a real database lock.
    struct LockHooks {
        db: Database,
        log: Log,
        /// Commit fails with this (systemd did not confirm the main PID).
        refuse_commit: Option<String>,
    }

    impl Handover for LockHooks {
        fn check(&mut self) -> Result<(), String> {
            Ok(())
        }
        async fn release(&mut self) {
            self.log.lock().push("release".into());
            self.db.release_lock();
        }
        async fn commit(&mut self, new_pid: u32) -> Result<(), String> {
            self.log.lock().push(format!("commit {new_pid}"));
            match &self.refuse_commit {
                Some(why) => Err(why.clone()),
                None => Ok(()),
            }
        }
        async fn resume(&mut self, committed: bool, stopping: bool) {
            self.log.lock().push(format!(
                "resume{}{}",
                if committed { " committed" } else { "" },
                if stopping { " stopping" } else { "" }
            ));
            relock(&self.db).await;
        }
    }

    fn setup() -> (tempfile::TempDir, LockHooks, Log) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let log: Log = Arc::default();
        (
            dir,
            LockHooks {
                db,
                log: log.clone(),
                refuse_commit: None,
            },
            log,
        )
    }

    fn quiet(dir: &Path) -> StatusWriter {
        StatusWriter::new(dir, None)
    }

    fn never_stop() -> (
        tokio::sync::watch::Sender<bool>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        tokio::sync::watch::channel(false)
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The lock moves only after `ready`; the new process bootstraps only
    /// after `released`, and goes on (accepts, records, notifies) only after
    /// `commit`, which comes after the main PID moved.
    #[tokio::test]
    async fn commit_comes_only_after_prepared_and_the_main_pid_moves_first() {
        let (dir, mut hooks, log) = setup();
        let (mut ours, theirs) = Control::pair().unwrap();
        let data = dir.path().to_path_buf();
        let stopped = Arc::new(AtomicUsize::new(0));
        let child_log = log.clone();
        let task = tokio::spawn(async move {
            let mut incoming = Incoming::new(theirs, 1);
            // Before `ready`: the old process holds the lock.
            assert!(matches!(
                DataDirLock::acquire(&data),
                Err(pill_router_core::CoreError::AlreadyRunning(_))
            ));
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                child_log.lock().is_empty(),
                "released before the new process was ready"
            );
            incoming.ready_then_wait_released().await.unwrap();
            child_log.lock().push("child saw released".into());
            // After `released` the lock is free for the new process.
            let db = Database::open(&data).unwrap();
            assert!(db.holds_lock());
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                !child_log.lock().iter().any(|l| l.starts_with("commit")),
                "committed before the new process was prepared"
            );
            incoming.prepared_then_wait_commit().await.unwrap();
            child_log.lock().push("child saw commit".into());
            incoming.serving().await.unwrap();
            // Keep the lock until the old side is done looking.
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(db);
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: stopped.clone(),
        };
        let (_tx, mut stop) = never_stop();
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
            &mut stop,
        )
        .await;
        assert_eq!(out, Outcome::Serving);
        assert_eq!(
            *log.lock(),
            strings(&[
                "release",
                "child saw released",
                "commit 2",
                "child saw commit"
            ])
        );
        assert!(!hooks.db.holds_lock());
        assert_eq!(stopped.load(Ordering::SeqCst), 0);
        if let Some(h) = child.done.take() {
            h.await.unwrap();
        }
    }

    /// The new process blocks until `released`, then until `commit`; an
    /// abort or the old process going away is a failure, never a go-ahead.
    #[tokio::test]
    async fn the_new_process_waits_for_released_then_commit() {
        let (mut old, new) = Control::pair().unwrap();
        let mut incoming = Incoming::new(new, 1);
        let wait = tokio::spawn(async move {
            incoming.ready_then_wait_released().await.unwrap();
            incoming.prepared_then_wait_commit().await.map(|_| incoming)
        });
        assert_eq!(old.recv().await.unwrap(), Some(Msg::Ready));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!wait.is_finished(), "went on before released");
        old.send(&Msg::Released).await.unwrap();
        assert_eq!(old.recv().await.unwrap(), Some(Msg::Prepared));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!wait.is_finished(), "went on before commit");
        old.send(&Msg::Commit).await.unwrap();
        let incoming = wait.await.unwrap().unwrap();
        incoming.serving().await.unwrap();
        assert_eq!(old.recv().await.unwrap(), Some(Msg::Serving));

        for how in ["abort", "gone"] {
            let (mut old, new) = Control::pair().unwrap();
            let mut incoming = Incoming::new(new, 1);
            let wait = tokio::spawn(async move {
                incoming.ready_then_wait_released().await?;
                incoming.prepared_then_wait_commit().await
            });
            assert_eq!(old.recv().await.unwrap(), Some(Msg::Ready));
            old.send(&Msg::Released).await.unwrap();
            assert_eq!(old.recv().await.unwrap(), Some(Msg::Prepared));
            if how == "abort" {
                old.send(&Msg::Abort).await.unwrap();
            } else {
                drop(old);
            }
            let err = wait.await.unwrap().unwrap_err().to_string();
            assert!(
                err.contains(if how == "abort" { "aborted" } else { "closed" }),
                "{err}"
            );
        }
    }

    /// A new process that fails its checks: the old one never lets go.
    #[tokio::test]
    async fn a_failed_preflight_keeps_the_lock_and_never_releases() {
        let (dir, mut hooks, log) = setup();
        let (mut ours, theirs) = Control::pair().unwrap();
        let stopped = Arc::new(AtomicUsize::new(0));
        let task = tokio::spawn(async move {
            let incoming = Incoming::new(theirs, 1);
            incoming.fail(&anyhow::anyhow!("config: bad toml")).await;
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: stopped.clone(),
        };
        let (_tx, mut stop) = never_stop();
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
            &mut stop,
        )
        .await;
        match out {
            Outcome::Failed {
                error, released, ..
            } => {
                assert!(error.contains("config: bad toml"), "{error}");
                assert!(!released);
            }
            o => panic!("{o:?}"),
        }
        assert!(log.lock().is_empty());
        assert!(hooks.db.holds_lock());
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
    }

    /// A new process that fails after `released`, or is not prepared within
    /// the deadline (it may already hold the lock): it is told to abort and
    /// stopped, nothing is committed, and the old one takes the lock back.
    #[tokio::test]
    async fn a_failure_or_a_missed_deadline_before_prepared_never_commits() {
        for hang in [false, true] {
            let (dir, mut hooks, log) = setup();
            let (mut ours, theirs) = Control::pair().unwrap();
            let data = dir.path().to_path_buf();
            let stopped = Arc::new(AtomicUsize::new(0));
            let saw_abort = Arc::new(AtomicUsize::new(0));
            let seen = saw_abort.clone();
            let task = tokio::spawn(async move {
                let mut incoming = Incoming::new(theirs, 1);
                incoming.ready_then_wait_released().await.unwrap();
                let db = Database::open(&data).unwrap();
                if hang {
                    // Holds the lock, never prepared; then sees the abort.
                    let r = incoming.control.recv().await.unwrap();
                    if r == Some(Msg::Abort) {
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                    std::future::pending::<()>().await;
                }
                drop(db);
                incoming.fail(&anyhow::anyhow!("bootstrap failed")).await;
            });
            let mut child = FakeChild {
                done: Some(task),
                stopped: stopped.clone(),
            };
            let (_tx, mut stop) = never_stop();
            let out = coordinate(
                &mut ours,
                &mut child,
                2,
                &mut hooks,
                Duration::from_secs(if hang { 5 } else { 10 }),
                &mut quiet(dir.path()),
                &mut stop,
            )
            .await;
            match out {
                Outcome::Failed {
                    error,
                    released,
                    committed,
                    stopping,
                } => {
                    assert!(released && !committed && !stopping);
                    if hang {
                        assert!(error.contains("not prepared within 5 s"), "{error}");
                    } else {
                        assert!(error.contains("bootstrap failed"), "{error}");
                    }
                }
                o => panic!("{o:?}"),
            }
            assert_eq!(*log.lock(), strings(&["release", "resume"]));
            assert!(hooks.db.holds_lock(), "lock not taken back (hang={hang})");
            assert_eq!(stopped.load(Ordering::SeqCst), 1);
            if hang {
                // Stopped after the abort went out.
                assert_eq!(saw_abort.load(Ordering::SeqCst), 1);
            }
        }
    }

    /// A stop asked for while the new process bootstraps aborts it; the old
    /// one takes its lock back but starts nothing (a shutdown follows).
    #[tokio::test]
    async fn a_stop_before_commit_aborts_and_resumes_for_shutdown() {
        let (dir, mut hooks, log) = setup();
        let (mut ours, theirs) = Control::pair().unwrap();
        let (tx, mut stop) = never_stop();
        let task = tokio::spawn(async move {
            let mut incoming = Incoming::new(theirs, 1);
            incoming.ready_then_wait_released().await.unwrap();
            let _ = tx.send(true);
            let r = incoming.prepared_then_wait_commit().await;
            assert!(r.is_err());
            std::future::pending::<()>().await;
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: Arc::new(AtomicUsize::new(0)),
        };
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
            &mut stop,
        )
        .await;
        match out {
            Outcome::Failed {
                error,
                committed,
                stopping,
                ..
            } => {
                assert!(error.contains("asked to stop"), "{error}");
                assert!(!committed && stopping);
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(*log.lock(), strings(&["release", "resume stopping"]));
        assert!(hooks.db.holds_lock());
    }

    /// A new process that dies after `commit` (before `serving`): the old
    /// one takes everything back, the main PID included.
    #[tokio::test]
    async fn a_death_after_commit_resumes_the_old_process() {
        let (dir, mut hooks, log) = setup();
        let (mut ours, theirs) = Control::pair().unwrap();
        let data = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let mut incoming = Incoming::new(theirs, 1);
            incoming.ready_then_wait_released().await.unwrap();
            let db = Database::open(&data).unwrap();
            incoming.prepared_then_wait_commit().await.unwrap();
            drop(db);
            drop(incoming);
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: Arc::new(AtomicUsize::new(0)),
        };
        let (_tx, mut stop) = never_stop();
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
            &mut stop,
        )
        .await;
        match out {
            Outcome::Failed {
                error, committed, ..
            } => {
                assert!(error.contains("exited before it was serving"), "{error}");
                assert!(committed);
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(
            *log.lock(),
            strings(&["release", "commit 2", "resume committed"])
        );
        assert!(hooks.db.holds_lock());
    }

    /// A new process that dies without a word.
    #[tokio::test]
    async fn an_early_exit_is_a_failure() {
        let (dir, mut hooks, _log) = setup();
        let (mut ours, theirs) = Control::pair().unwrap();
        let task = tokio::spawn(async move {
            drop(theirs);
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: Arc::new(AtomicUsize::new(0)),
        };
        let (_tx, mut stop) = never_stop();
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
            &mut stop,
        )
        .await;
        match out {
            Outcome::Failed {
                error, released, ..
            } => {
                assert!(error.contains("exited before it was ready"), "{error}");
                assert!(!released);
            }
            o => panic!("{o:?}"),
        }
        assert!(hooks.db.holds_lock());
    }

    #[test]
    fn only_an_abnormal_exit_outside_a_stop_is_a_crash_while_draining() {
        use std::os::unix::process::ExitStatusExt;
        let killed = std::process::ExitStatus::from_raw(9); // SIGKILL
        let failed = std::process::ExitStatus::from_raw(1 << 8); // exit 1
        let clean = std::process::ExitStatus::from_raw(0);
        let crash = crashed_while_draining(&killed, false).expect("a signal is a crash");
        assert!(crash.contains("signal: 9"), "{crash}");
        let crash = crashed_while_draining(&failed, false).expect("a non-zero exit is a crash");
        assert!(crash.contains("exit status: 1"), "{crash}");
        assert_eq!(crashed_while_draining(&clean, false), None);
        // During a stop every exit is expected (systemd stops the cgroup).
        assert_eq!(crashed_while_draining(&killed, true), None);
        assert_eq!(crashed_while_draining(&failed, true), None);
        assert_eq!(crashed_while_draining(&clean, true), None);
    }
}
