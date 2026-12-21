//! Hot-swap upgrades: the running router hands its listening socket to a
//! freshly started copy of its binary, so no connection is ever refused.
//!
//! 1. `pill-router upgrade` (or `systemctl reload`) sends `SIGUSR2`.
//! 2. The old process starts the binary at its configured path with the
//!    listening socket as fd 3 (`LISTEN_FDS=1`) and a control channel (a
//!    Unix socket pair) on its stdin.
//! 3. The new process checks itself before anything changes (config, vault
//!    key, harness binaries, no pending schema migration) and says `ready`.
//! 4. The old process stops accepting (the socket stays open: new connects
//!    queue in the kernel backlog), stops its background work, flushes,
//!    releases the data-dir lock and says `released`.
//! 5. The new process takes the lock, bootstraps, accepts on the inherited
//!    socket and says `serving`. The old one drains its in-flight requests
//!    and exits.
//!
//! Any failure before `serving` rolls back: the new process is stopped and
//! the old one takes its lock back, restarts its background work and
//! accepts again.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Set in the new process to the old one's PID; its stdin is the control
/// channel.
pub const UPGRADE_FROM_ENV: &str = "PILL_ROUTER_UPGRADE_FROM";
/// How long the new process has to reach `serving` unless asked otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounds on a requested timeout.
pub const MIN_TIMEOUT_SECS: u64 = 5;
pub const MAX_TIMEOUT_SECS: u64 = 3600;
/// Under `<data_dir>/private`: the running router's PID.
pub const PID_FILE: &str = "router.pid";
/// Under `<data_dir>/private`: the pending `upgrade` request.
pub const REQUEST_FILE: &str = "upgrade.request";
/// How long the old process keeps trying to take the lock back after a
/// failed handover (the stopped new process may still be exiting).
const RELOCK_FOR: Duration = Duration::from_secs(10);

/// Path of the PID file for `data_dir`.
pub fn pid_path(data_dir: &Path) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .private
        .join(PID_FILE)
}

/// Path of the upgrade request file for `data_dir`.
pub fn request_path(data_dir: &Path) -> PathBuf {
    pill_router_core::layout::DataLayout::of(data_dir)
        .private
        .join(REQUEST_FILE)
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

/// What `pill-router upgrade` asks for.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub nonce: String,
    pub timeout_secs: u64,
}

impl Request {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
    }

    /// Take (read and remove) the pending request, if any. A missing,
    /// unreadable or malformed one is `None` (the handover runs with the
    /// defaults and reports to the log only).
    pub fn take(data_dir: &Path) -> Option<Request> {
        let path = request_path(data_dir);
        let text = std::fs::read_to_string(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        let req: Request = serde_json::from_str(&text).ok()?;
        valid_nonce(&req.nonce).then_some(req)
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

/// Remove upgrade status files older than a day (left by an `upgrade`
/// command that was interrupted before it read its answer).
pub fn sweep_stale_status_files(data_dir: &Path) {
    let private = pill_router_core::layout::DataLayout::of(data_dir).private;
    let Ok(entries) = std::fs::read_dir(&private) else {
        return;
    };
    let day = Duration::from_secs(24 * 3600);
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("upgrade-") && name.ends_with(".status")) {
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

impl Supervisor {
    /// Look at this process's environment. Everything looked at is
    /// inherited by a process a handover starts, so each generation sees the
    /// same supervisor.
    pub fn detect() -> Supervisor {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        let pid = std::process::id();
        #[cfg(unix)]
        let ppid = rustix::process::getppid().map(|p| p.as_raw_nonzero().get() as u32);
        #[cfg(not(unix))]
        let ppid: Option<u32> = None;
        let in_container =
            Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
        // The container's main process, or the one an init shim (`--init`)
        // started: either way the container ends with the old process.
        if pid == 1 || (in_container && ppid == Some(1)) {
            return Supervisor::Container;
        }
        if env("NOTIFY_SOCKET").is_some() {
            return Supervisor::Systemd { notify: true };
        }
        // `INVOCATION_ID` alone also reaches shells a desktop's services
        // start: only the process systemd itself started counts.
        if env("INVOCATION_ID").is_some() {
            let main = match env("SYSTEMD_EXEC_PID") {
                Some(v) => v.to_str().and_then(|v| v.parse::<u32>().ok()) == Some(pid),
                None => ppid == Some(1),
            };
            if main {
                return Supervisor::Systemd { notify: false };
            }
        }
        // launchd names the job; terminal sessions carry `0` or an
        // `application.*` name.
        if env("XPC_SERVICE_NAME").is_some_and(|v| {
            let v = v.to_string_lossy();
            v != "0" && !v.starts_with("application.")
        }) {
            return Supervisor::Launchd;
        }
        Supervisor::None
    }

    /// Why a hot swap cannot run under this supervisor, if it cannot.
    pub fn refusal(self) -> Option<&'static str> {
        match self {
            Supervisor::None | Supervisor::Systemd { notify: true } => None,
            Supervisor::Systemd { notify: false } => Some(
                "the systemd unit is not Type=notify, so systemd would stop the new process when the old one exits; reinstall the unit with `pill-router service install` (or add Type=notify and NotifyAccess=all), or run `pill-router upgrade --hard`",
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
    Ready,
    Released,
    Serving,
    Error(String),
}

impl Msg {
    fn encode(&self) -> String {
        match self {
            Msg::Ready => "ready\n".into(),
            Msg::Released => "released\n".into(),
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
    /// go. Fails when it goes away or says anything else.
    pub async fn ready_then_wait_released(&mut self) -> anyhow::Result<()> {
        self.control.send(&Msg::Ready).await?;
        match self.control.recv().await? {
            Some(Msg::Released) => Ok(()),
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

/// The new process as the old one sees it.
pub trait NewProcess {
    /// Resolves when it has exited, describing how.
    fn exited(&mut self) -> impl std::future::Future<Output = String> + Send;
    /// Stop it and wait until it has exited.
    fn stop(&mut self) -> impl std::future::Future<Output = ()> + Send;
}

/// What the old process does at each turn of a handover.
pub trait Handover {
    /// Stop accepting (the socket stays open), stop background work, flush,
    /// release the data-dir lock.
    fn release(&mut self) -> impl std::future::Future<Output = ()> + Send;
    /// Undo [`Handover::release`] after a failure: take the lock back,
    /// restart background work, accept again.
    fn resume(&mut self) -> impl std::future::Future<Output = ()> + Send;
}

/// How a handover ended for the old process.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The new process serves; the old one drains and exits.
    Serving,
    /// The old process serves on.
    Failed { error: String, released: bool },
}

/// Run the old process's side of a handover until `serving` or a failure,
/// within `timeout` of the start. Each phase is logged and passed to
/// `status`. On a failure the new process is stopped (and has exited)
/// before the old one resumes.
#[cfg(unix)]
pub async fn coordinate<P: NewProcess, H: Handover>(
    control: &mut Control,
    child: &mut P,
    child_pid: u32,
    hooks: &mut H,
    timeout: Duration,
    status: &mut StatusWriter,
) -> Outcome {
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + timeout;
    let ms = |since: Instant| since.elapsed().as_millis() as u64;
    let old_pid = std::process::id();

    // a. The new process checks itself.
    let waited = wait_for(control, child, deadline, Msg::Ready, "ready", timeout).await;
    if let Err(error) = waited {
        child.stop().await;
        return failed(status, error, false);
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

    // b. Stop accepting and let the lock go.
    hooks.release().await;
    if let Err(e) = control.send(&Msg::Released).await {
        child.stop().await;
        hooks.resume().await;
        return failed(
            status,
            format!("could not reach the new process: {e}"),
            true,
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

    // c. The new process takes over.
    let waited = wait_for(control, child, deadline, Msg::Serving, "serving", timeout).await;
    if let Err(error) = waited {
        child.stop().await;
        hooks.resume().await;
        return failed(status, error, true);
    }
    let serving_ms = ms(start);
    tracing::info!(
        old_pid,
        new_pid = child_pid,
        ms = serving_ms,
        phase_ms = serving_ms - released_ms,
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
fn failed(status: &mut StatusWriter, error: String, released: bool) -> Outcome {
    tracing::warn!(
        old_pid = std::process::id(),
        error = %error,
        "upgrade: rolled back; this process keeps serving"
    );
    status.update(|s| {
        s.phase = Some(Phase::Failed);
        s.error = Some(error.clone());
    });
    Outcome::Failed { error, released }
}

#[cfg(unix)]
async fn wait_for<P: NewProcess>(
    control: &mut Control,
    child: &mut P,
    deadline: tokio::time::Instant,
    want: Msg,
    what: &str,
    timeout: Duration,
) -> Result<(), String> {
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
        _ = tokio::time::sleep_until(deadline) => Err(format!(
            "the new process was not {what} within {} s",
            timeout.as_secs()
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

/// The listening socket this process was handed (`LISTEN_FDS`: a handover,
/// or systemd socket activation), if any.
pub fn inherited_listener() -> anyhow::Result<Option<tokio::net::TcpListener>> {
    let mut fds = listenfd::ListenFd::from_env();
    if fds.len() == 0 {
        return Ok(None);
    }
    let Some(l) = fds
        .take_tcp_listener(0)
        .map_err(|e| anyhow::anyhow!("inherited socket: {e}"))?
    else {
        return Ok(None);
    };
    l.set_nonblocking(true)?;
    Ok(Some(tokio::net::TcpListener::from_std(l)?))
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
        #[cfg(unix)]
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

    #[test]
    fn requests_are_taken_once_and_timeouts_clamped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("private")).unwrap();
        assert_eq!(Request::take(dir.path()), None);
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let req = Request {
            nonce: nonce.clone(),
            timeout_secs: 1,
        };
        std::fs::write(request_path(dir.path()), serde_json::to_vec(&req).unwrap()).unwrap();
        let got = Request::take(dir.path()).unwrap();
        assert_eq!(got, req);
        assert_eq!(got.timeout(), Duration::from_secs(MIN_TIMEOUT_SECS));
        assert_eq!(Request::take(dir.path()), None, "taken once");
        // A nonce that is not a plain name is never used for a path.
        std::fs::write(
            request_path(dir.path()),
            r#"{"nonce":"../x","timeout_secs":60}"#,
        )
        .unwrap();
        assert_eq!(Request::take(dir.path()), None);

        let mut w = StatusWriter::new(dir.path(), Some(&req));
        w.update(|s| s.phase = Some(Phase::Spawned));
        let s = Status::read(dir.path(), &nonce).unwrap();
        assert_eq!(s.phase, Some(Phase::Spawned));
        assert_eq!(s.old_pid, std::process::id());
        // Without a request, nothing is written.
        let mut quiet = StatusWriter::new(dir.path(), None);
        quiet.update(|s| s.phase = Some(Phase::Failed));
        let files = std::fs::read_dir(dir.path().join("private"))
            .unwrap()
            .count();
        assert_eq!(files, 1);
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
            if let Some(h) = self.done.take() {
                h.abort();
                let _ = h.await;
            }
        }
    }

    /// The old process's hooks against a real database lock.
    struct LockHooks {
        db: Database,
        log: Arc<parking_lot::Mutex<Vec<&'static str>>>,
    }

    impl Handover for LockHooks {
        async fn release(&mut self) {
            self.log.lock().push("release");
            self.db.release_lock();
        }
        async fn resume(&mut self) {
            self.log.lock().push("resume");
            relock(&self.db).await;
        }
    }

    fn setup() -> (
        tempfile::TempDir,
        LockHooks,
        Arc<parking_lot::Mutex<Vec<&'static str>>>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
        (
            dir,
            LockHooks {
                db,
                log: log.clone(),
            },
            log,
        )
    }

    fn quiet(dir: &Path) -> StatusWriter {
        StatusWriter::new(dir, None)
    }

    /// The lock moves only after `ready`, and the new process cannot go on
    /// (take the lock, serve) before `released`.
    #[tokio::test]
    async fn the_lock_moves_only_after_ready_and_serving_waits_for_released() {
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
            child_log.lock().push("child saw released");
            // After `released` the lock is free for the new process.
            let db = Database::open(&data).unwrap();
            assert!(db.holds_lock());
            incoming.serving().await.unwrap();
            // Keep the lock until the old side is done looking.
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(db);
        });
        let mut child = FakeChild {
            done: Some(task),
            stopped: stopped.clone(),
        };
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
        )
        .await;
        assert_eq!(out, Outcome::Serving);
        assert_eq!(*log.lock(), vec!["release", "child saw released"]);
        assert!(!hooks.db.holds_lock());
        assert_eq!(stopped.load(Ordering::SeqCst), 0);
        if let Some(h) = child.done.take() {
            h.await.unwrap();
        }
    }

    /// The new process blocks in `ready_then_wait_released` until the old
    /// one says `released`.
    #[tokio::test]
    async fn the_new_process_waits_for_released() {
        let (mut old, new) = Control::pair().unwrap();
        let mut incoming = Incoming::new(new, 1);
        let wait =
            tokio::spawn(
                async move { incoming.ready_then_wait_released().await.map(|_| incoming) },
            );
        assert_eq!(old.recv().await.unwrap(), Some(Msg::Ready));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!wait.is_finished(), "went on before released");
        old.send(&Msg::Released).await.unwrap();
        let incoming = wait.await.unwrap().unwrap();
        incoming.serving().await.unwrap();
        assert_eq!(old.recv().await.unwrap(), Some(Msg::Serving));

        // The old process going away is a failure, never a go-ahead.
        let (old, new) = Control::pair().unwrap();
        let mut incoming = Incoming::new(new, 1);
        drop(old);
        assert!(incoming.ready_then_wait_released().await.is_err());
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
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
        )
        .await;
        match out {
            Outcome::Failed { error, released } => {
                assert!(error.contains("config: bad toml"), "{error}");
                assert!(!released);
            }
            o => panic!("{o:?}"),
        }
        assert!(log.lock().is_empty());
        assert!(hooks.db.holds_lock());
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
    }

    /// A new process that fails after `released` (or never says
    /// `serving`): it is stopped, then the old one takes the lock back.
    #[tokio::test]
    async fn a_failure_after_released_rolls_back_and_relocks() {
        for hang in [false, true] {
            let (dir, mut hooks, log) = setup();
            let (mut ours, theirs) = Control::pair().unwrap();
            let data = dir.path().to_path_buf();
            let stopped = Arc::new(AtomicUsize::new(0));
            let task = tokio::spawn(async move {
                let mut incoming = Incoming::new(theirs, 1);
                incoming.ready_then_wait_released().await.unwrap();
                let db = Database::open(&data).unwrap();
                if hang {
                    // Holds the lock and never says `serving`.
                    std::future::pending::<()>().await;
                }
                drop(db);
                incoming.fail(&anyhow::anyhow!("bootstrap failed")).await;
            });
            let mut child = FakeChild {
                done: Some(task),
                stopped: stopped.clone(),
            };
            let out = coordinate(
                &mut ours,
                &mut child,
                2,
                &mut hooks,
                Duration::from_secs(if hang { 5 } else { 10 }),
                &mut quiet(dir.path()),
            )
            .await;
            match out {
                Outcome::Failed { error, released } => {
                    assert!(released);
                    if hang {
                        assert!(error.contains("not serving within 5 s"), "{error}");
                    } else {
                        assert!(error.contains("bootstrap failed"), "{error}");
                    }
                }
                o => panic!("{o:?}"),
            }
            assert_eq!(*log.lock(), vec!["release", "resume"]);
            assert!(hooks.db.holds_lock(), "lock not taken back (hang={hang})");
            assert_eq!(stopped.load(Ordering::SeqCst), 1);
        }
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
        let out = coordinate(
            &mut ours,
            &mut child,
            2,
            &mut hooks,
            Duration::from_secs(10),
            &mut quiet(dir.path()),
        )
        .await;
        match out {
            Outcome::Failed { error, released } => {
                assert!(error.contains("exited before it was ready"), "{error}");
                assert!(!released);
            }
            o => panic!("{o:?}"),
        }
        assert!(hooks.db.holds_lock());
    }
}
