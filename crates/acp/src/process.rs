//! Ownership of harness and provider CLI processes, descendants included.
//!
//! Every child spawned through [`crate::harness::scrubbed_command`] leads its
//! own process group (`pgid == pid`). [`OwnedChild`] keeps that group id for
//! the child's whole life, even after the direct child has been reaped, so
//! helpers it started (`agy_acp_server`, `claude-agent-acp` workers, shells)
//! are ended with it: gracefully by [`OwnedChild::shutdown`], or at once when
//! it is dropped without one. Descendants that left the group (their own
//! session or process group) are found from a process-table snapshot taken
//! while the child is still alive, and are only signaled after their identity
//! (start time) is checked again, so a reused pid is never hit.

use std::ops::{Deref, DerefMut};
use std::process::Output;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};

/// How often a shutdown checks whether the process group has exited.
#[cfg(unix)]
const POLL: Duration = Duration::from_millis(20);
/// Bound on reaping the direct child once it has been killed.
const REAP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long [`OwnedChild::output`] keeps reading pipes after the child exits.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// A child process that owns its process group.
pub struct OwnedChild {
    inner: Child,
    /// The child's process group, taken at spawn and kept after it is reaped.
    #[cfg(unix)]
    pgid: Option<rustix::process::Pid>,
}

impl OwnedChild {
    /// Take ownership of a just-spawned child (and its process group).
    pub fn new(inner: Child) -> Self {
        Self {
            #[cfg(unix)]
            pgid: inner
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
            inner,
        }
    }

    /// End the child and everything it started: SIGTERM to its process group,
    /// SIGKILL to whatever of the group is left after `grace`, the direct
    /// child reaped (bounded), then descendants that left the group, by the
    /// same TERM-then-KILL steps.
    ///
    /// The group id stays recorded until the group has been killed, so a
    /// shutdown cancelled mid-grace still leaves [`Drop`] to end the group.
    pub async fn shutdown(&mut self, grace: Duration) {
        #[cfg(unix)]
        let snapshot = match (self.pgid, self.inner.id()) {
            (Some(_), Some(pid)) => tree::descendants(pid).await,
            _ => Vec::new(),
        };
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            use rustix::process::{Signal, kill_process_group, test_kill_process_group};
            let _ = kill_process_group(pgid, Signal::TERM);
            let deadline = tokio::time::Instant::now() + grace;
            loop {
                // Reap the leader as soon as it exits: a zombie still counts
                // as a member of its group.
                let _ = self.inner.try_wait();
                if !tree::group_alive(pgid).await || tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
            // Whatever is still in the group (past the grace, or a member the
            // process table could not show) is killed.
            if test_kill_process_group(pgid).is_ok() {
                let _ = kill_process_group(pgid, Signal::KILL);
            }
        }
        if !matches!(self.inner.try_wait(), Ok(Some(_))) {
            let _ = self.inner.start_kill();
            let _ = tokio::time::timeout(REAP_TIMEOUT, self.inner.wait()).await;
        }
        #[cfg(unix)]
        {
            self.pgid = None;
        }
        #[cfg(unix)]
        tree::terminate(&snapshot, grace).await;
    }

    /// Wait for the child to exit and collect its output (like
    /// [`Command::output`], for a child spawned with piped stdout/stderr).
    ///
    /// Pipes are read while waiting, but the reply is the child's: once it
    /// exits, the rest of its process group is killed (a helper that keeps
    /// stdout open cannot hold the call) and the pipes are drained for at
    /// most [`DRAIN_TIMEOUT`]. On error or a dropped future, [`Drop`] ends
    /// the group.
    pub async fn output(mut self) -> std::io::Result<Output> {
        let mut stdout = self.inner.stdout.take();
        let mut stderr = self.inner.stderr.take();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (mut obuf, mut ebuf) = ([0u8; 8192], [0u8; 8192]);
        let status = loop {
            tokio::select! {
                r = self.inner.wait() => break r?,
                r = read_some(&mut stdout, &mut obuf) => keep(r?, &mut stdout, &obuf, &mut out),
                r = read_some(&mut stderr, &mut ebuf) => keep(r?, &mut stderr, &ebuf, &mut err),
            }
        };
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
            while stdout.is_some() || stderr.is_some() {
                tokio::select! {
                    r = read_some(&mut stdout, &mut obuf) => match r {
                        Ok(n) => keep(n, &mut stdout, &obuf, &mut out),
                        Err(_) => stdout = None,
                    },
                    r = read_some(&mut stderr, &mut ebuf) => match r {
                        Ok(n) => keep(n, &mut stderr, &ebuf, &mut err),
                        Err(_) => stderr = None,
                    },
                }
            }
        })
        .await;
        Ok(Output {
            status,
            stdout: out,
            stderr: err,
        })
    }
}

/// One read from a pipe that is still open; never resolves once it closed.
async fn read_some<R: AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match pipe {
        Some(p) => p.read(buf).await,
        None => std::future::pending().await,
    }
}

/// Keep the `n` bytes just read into `buf`, closing `pipe` at EOF.
fn keep<R>(n: usize, pipe: &mut Option<R>, buf: &[u8], dst: &mut Vec<u8>) {
    if n == 0 {
        *pipe = None;
    } else {
        dst.extend_from_slice(&buf[..n]);
    }
}

/// Spawn `cmd` and collect its output within `limit`, ending its whole
/// process group on timeout (where [`Command::output`] would only kill the
/// direct child, and only on drop).
pub async fn output_within(
    cmd: &mut Command,
    limit: Duration,
) -> Result<std::io::Result<Output>, tokio::time::error::Elapsed> {
    let child = match cmd.spawn() {
        Ok(c) => OwnedChild::new(c),
        Err(e) => return Ok(Err(e)),
    };
    tokio::time::timeout(limit, child.output()).await
}

impl Deref for OwnedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.inner
    }
}

impl DerefMut for OwnedChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.inner
    }
}

impl std::fmt::Debug for OwnedChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedChild")
            .field("pid", &self.inner.id())
            .finish()
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        // `kill_on_drop` covers the direct child; the group id outlives its
        // reaping, so the rest of the group cannot escape either.
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
    }
}

/// Descendant snapshots and identity-checked termination.
#[cfg(unix)]
mod tree {
    use rustix::process::{
        Pid, Signal, getpgid, kill_process, kill_process_group, test_kill_process,
        test_kill_process_group,
    };
    use std::time::Duration;

    /// A process found in a snapshot, with the start time that tells it
    /// apart from a later process given the same pid.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct Tracked {
        pub(super) pid: i32,
        pub(super) start: Option<String>,
    }

    #[derive(Clone, Debug)]
    struct Entry {
        pid: i32,
        ppid: i32,
        start: Option<String>,
    }

    /// Every live descendant of `root` from one process-table snapshot.
    ///
    /// Descendants are found by parent pid, so a daemon that double-forked
    /// (and was reparented to init before the snapshot) is not found; its
    /// own process group is not ended unless it stayed in the child's.
    pub(super) async fn descendants(root: u32) -> Vec<Tracked> {
        let Ok(root) = i32::try_from(root) else {
            return Vec::new();
        };
        let table = table().await;
        let mut found: Vec<Tracked> = Vec::new();
        let mut frontier = vec![root];
        while let Some(parent) = frontier.pop() {
            for e in &table {
                if e.ppid == parent && e.pid > 1 && !found.iter().any(|t| t.pid == e.pid) {
                    found.push(Tracked {
                        pid: e.pid,
                        start: e.start.clone(),
                    });
                    frontier.push(e.pid);
                }
            }
        }
        found
    }

    /// The process table: `/proc` on Linux, else `ps`.
    async fn table() -> Vec<Entry> {
        #[cfg(target_os = "linux")]
        {
            let t = tokio::task::spawn_blocking(proc_table)
                .await
                .unwrap_or_default();
            if !t.is_empty() {
                return t;
            }
        }
        ps_table().await
    }

    /// Bound on one `ps` run, so a wedged `ps` cannot hang a shutdown.
    const PS_TIMEOUT: Duration = Duration::from_secs(2);

    /// `/proc/<pid>/stat`, decoded lossily: a command name that is not UTF-8
    /// must not hide a live process.
    #[cfg(target_os = "linux")]
    fn read_stat(pid: i32) -> std::io::Result<Option<Stat>> {
        let raw = std::fs::read(format!("/proc/{pid}/stat"))?;
        Ok(parse_stat(&String::from_utf8_lossy(&raw)))
    }

    #[cfg(target_os = "linux")]
    fn proc_stats() -> Vec<(i32, Stat)> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|d| d.file_name().to_str()?.parse::<i32>().ok())
            .filter_map(|pid| Some((pid, read_stat(pid).ok()??)))
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn proc_table() -> Vec<Entry> {
        proc_stats()
            .into_iter()
            .filter(|(_, s)| !s.exited())
            .map(|(pid, s)| Entry {
                pid,
                ppid: s.ppid,
                start: Some(s.start),
            })
            .collect()
    }

    /// The fields of a `/proc/<pid>/stat` line used here.
    #[derive(Debug, PartialEq, Eq)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) struct Stat {
        state: String,
        ppid: i32,
        pgrp: i32,
        start: String,
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    impl Stat {
        /// A zombie (or dead) process: it has exited and only waits to be
        /// reaped, which a container's init may never do.
        fn exited(&self) -> bool {
            matches!(self.state.as_str(), "Z" | "X" | "x")
        }
    }

    /// State, ppid, pgrp and start time from a `/proc/<pid>/stat` line:
    /// fields 3, 4, 5 and 22, counted after the parenthesized command name
    /// (which may itself hold spaces and parentheses).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) fn parse_stat(stat: &str) -> Option<Stat> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let start = fields.get(19)?;
        start.parse::<u64>().ok()?;
        Some(Stat {
            state: (*fields.first()?).to_string(),
            ppid: fields.get(1)?.parse().ok()?,
            pgrp: fields.get(2)?.parse().ok()?,
            start: (*start).to_string(),
        })
    }

    /// Whether any process of group `pgid` is still running. On Linux an
    /// exited member that nobody has reaped yet (a zombie) does not count;
    /// the `/proc` scan runs off the async workers.
    pub(super) async fn group_alive(pgid: Pid) -> bool {
        if test_kill_process_group(pgid).is_err() {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let g = pgid.as_raw_pid();
            let scan = tokio::task::spawn_blocking(move || {
                let stats = proc_stats();
                (!stats.is_empty()).then(|| stats.iter().any(|(_, s)| s.pgrp == g && !s.exited()))
            })
            .await;
            if let Ok(Some(alive)) = scan {
                return alive;
            }
        }
        true
    }

    fn ps() -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("ps");
        cmd.env_clear()
            .env("PATH", "/bin:/usr/bin")
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    async fn ps_table() -> Vec<Entry> {
        let run = ps().args(["-A", "-o", "pid=,ppid=,lstart="]).output();
        let Ok(Ok(out)) = tokio::time::timeout(PS_TIMEOUT, run).await else {
            tracing::warn!("no process table (/proc or ps): harness descendants cannot be traced");
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut cols = line.split_whitespace();
                let pid = cols.next()?.parse().ok()?;
                let ppid = cols.next()?.parse().ok()?;
                let start = cols.collect::<Vec<_>>().join(" ");
                Some(Entry {
                    pid,
                    ppid,
                    start: (!start.is_empty()).then_some(start),
                })
            })
            .collect()
    }

    /// `pid`'s start time as the process table reports it now; `None` once
    /// it has exited (a zombie included).
    async fn start_time(pid: i32) -> Option<String> {
        #[cfg(target_os = "linux")]
        match read_stat(pid) {
            Ok(stat) => return stat.filter(|s| !s.exited()).map(|s| s.start),
            // Gone. Only a missing `/proc` itself falls back to `ps`.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && std::path::Path::new("/proc/self/stat").exists() =>
            {
                return None;
            }
            Err(_) => {}
        }
        let pid_arg = pid.to_string();
        let run = ps().args(["-o", "stat=,lstart=", "-p", &pid_arg]).output();
        let out = tokio::time::timeout(PS_TIMEOUT, run).await.ok()?.ok()?;
        let line = String::from_utf8_lossy(&out.stdout);
        let mut cols = line.split_whitespace();
        if cols.next()?.starts_with('Z') {
            return None;
        }
        let s = cols.collect::<Vec<_>>().join(" ");
        (!s.is_empty()).then_some(s)
    }

    /// Whether `t.pid` is still the process the snapshot found.
    async fn still_same(t: &Tracked) -> bool {
        let Some(pid) = Pid::from_raw(t.pid) else {
            return false;
        };
        match &t.start {
            Some(start) => start_time(t.pid).await.as_ref() == Some(start),
            None => test_kill_process(pid).is_ok(),
        }
    }

    /// What to signal for one verified process: its whole group when it
    /// leads one (the kernel never reuses a live group's id), else the pid.
    #[derive(Clone, Copy)]
    enum Target {
        Group(Pid),
        Process(Pid),
    }

    /// SIGTERM the `tracked` processes (and the groups they lead), then
    /// SIGKILL whatever is still running after `grace`. A pid whose process
    /// has exited, or been reused by another, is never signaled.
    pub(super) async fn terminate(tracked: &[Tracked], grace: Duration) {
        let mut targets: Vec<(Target, &Tracked)> = Vec::new();
        for t in tracked {
            if !still_same(t).await {
                continue;
            }
            let Some(pid) = Pid::from_raw(t.pid) else {
                continue;
            };
            let target = if getpgid(Some(pid)).is_ok_and(|g| g == pid) {
                Target::Group(pid)
            } else {
                Target::Process(pid)
            };
            targets.push((target, t));
        }
        if targets.is_empty() {
            return;
        }
        for (target, t) in &targets {
            send(*target, t, Signal::TERM).await;
        }
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let mut any = false;
            for (target, t) in &targets {
                if current(*target, t).await {
                    any = true;
                    break;
                }
            }
            if !any || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (target, t) in &targets {
            send(*target, t, Signal::KILL).await;
        }
    }

    /// Whether a target is still running (a plain pid re-verified, as it may
    /// have been reused during the grace).
    async fn current(target: Target, t: &Tracked) -> bool {
        match target {
            Target::Group(g) => group_alive(g).await,
            Target::Process(_) => still_same(t).await,
        }
    }

    async fn send(target: Target, t: &Tracked, sig: Signal) {
        if !current(target, t).await {
            return;
        }
        let _ = match target {
            Target::Group(g) => kill_process_group(g, sig),
            Target::Process(p) => kill_process(p, sig),
        };
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_stat_with_odd_command_names() {
            let stat = "4242 (my (odd) cmd) S 17 4240 4240 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 987654 1000 10";
            let s = parse_stat(stat).unwrap();
            assert_eq!(
                s,
                Stat {
                    state: "S".into(),
                    ppid: 17,
                    pgrp: 4240,
                    start: "987654".into(),
                }
            );
            assert!(!s.exited());
            let zombie = stat.replace(") S ", ") Z ");
            assert!(parse_stat(&zombie).unwrap().exited());
            assert_eq!(parse_stat("garbage"), None);
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    /// Whether `pid` is a running (not exited, not zombie) process.
    pub(crate) async fn running(pid: i32) -> bool {
        #[cfg(target_os = "linux")]
        {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => {
                    let state = stat
                        .rfind(')')
                        .and_then(|i| stat[i + 1..].split_whitespace().next())
                        .unwrap_or("");
                    state != "Z" && state != "X"
                }
                Err(_) => false,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let out = tokio::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .await
                .unwrap();
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !s.is_empty() && !s.starts_with('Z')
        }
    }

    /// Wait until every pid in `pids` is gone (or fail after `within`).
    pub(crate) async fn assert_gone(pids: &[i32], within: Duration) {
        let deadline = Instant::now() + within;
        loop {
            let mut alive = Vec::new();
            for &p in pids {
                if running(p).await {
                    alive.push(p);
                }
            }
            if alive.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "still running: {alive:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The pid a script wrote to `file`, once it is there.
    pub(crate) async fn read_pid(file: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(s) = std::fs::read_to_string(file) {
                if let Ok(p) = s.trim().parse() {
                    return p;
                }
            }
            assert!(Instant::now() < deadline, "no pid in {}", file.display());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn group_of(pid: i32) -> Option<i32> {
        let pid = rustix::process::Pid::from_raw(pid)?;
        rustix::process::getpgid(Some(pid))
            .ok()
            .map(|g| g.as_raw_nonzero().get())
    }

    /// `sh -c script` through the crate's scrubbed command (own process group).
    fn sh(dir: &Path, script: &str) -> OwnedChild {
        let mut cmd = crate::harness::scrubbed_command("sh", dir);
        cmd.args(["-c", script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        OwnedChild::new(cmd.spawn().unwrap())
    }

    #[tokio::test]
    async fn children_lead_their_own_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = sh(dir.path(), "sleep 60");
        let pid = child.id().unwrap() as i32;
        assert_eq!(group_of(pid), Some(pid));
        assert_ne!(group_of(pid), group_of(std::process::id() as i32));
        child.shutdown(Duration::from_secs(2)).await;
        assert_gone(&[pid], Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn shutdown_reaps_a_grandchild_in_a_detached_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gc.pid");
        // The grandchild leaves the child's process group (its own session
        // where `setsid` exists, else its own group via perl).
        let script = format!(
            "if command -v setsid >/dev/null 2>&1; then setsid sleep 60 & \
             else perl -e 'setpgrp(0,0); exec @ARGV' sleep 60 & fi; \
             echo $! > '{}'; wait",
            file.display()
        );
        let mut child = sh(dir.path(), &script);
        let pid = child.id().unwrap() as i32;
        let gc = read_pid(&file).await;
        // Wait until it has really left the group before shutting down.
        let deadline = Instant::now() + Duration::from_secs(10);
        while group_of(gc) == Some(pid) {
            assert!(Instant::now() < deadline, "grandchild never left the group");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(group_of(gc).is_some_and(|g| g != pid));
        child.shutdown(Duration::from_secs(2)).await;
        assert_gone(&[pid, gc], Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn drop_without_shutdown_kills_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gc.pid");
        let child = sh(
            dir.path(),
            &format!("sleep 60 & echo $! > '{}'; wait", file.display()),
        );
        let pid = child.id().unwrap() as i32;
        let gc = read_pid(&file).await;
        assert_eq!(group_of(gc), Some(pid));
        drop(child);
        assert_gone(&[gc], Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn ignored_sigterm_escalates_to_sigkill_after_the_grace() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gc.pid");
        let mut child = sh(
            dir.path(),
            &format!(
                "trap '' TERM; sleep 60 & echo $! > '{}'; wait",
                file.display()
            ),
        );
        let pid = child.id().unwrap() as i32;
        let gc = read_pid(&file).await;
        let grace = Duration::from_millis(150);
        let started = Instant::now();
        child.shutdown(grace).await;
        let took = started.elapsed();
        assert!(took >= grace, "SIGKILL before the grace ran out: {took:?}");
        assert!(
            took < Duration::from_secs(3),
            "escalation too slow: {took:?}"
        );
        assert_gone(&[pid, gc], Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn a_cancelled_shutdown_still_ends_the_group_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gc.pid");
        let mut child = sh(
            dir.path(),
            &format!(
                "trap '' TERM; sleep 60 & echo $! > '{}'; wait",
                file.display()
            ),
        );
        let pid = child.id().unwrap() as i32;
        let gc = read_pid(&file).await;
        // Cancelled mid-grace: TERM is ignored, the KILL step never runs.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(300),
            child.shutdown(Duration::from_secs(30)),
        )
        .await;
        assert!(cancelled.is_err());
        assert!(running(gc).await, "the grace never ran out");
        drop(child);
        assert_gone(&[pid, gc], Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn output_returns_when_the_child_exits_even_if_a_helper_holds_its_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("gc.pid");
        let mut cmd = crate::harness::scrubbed_command("sh", dir.path());
        // The helper inherits stdout/stderr and would keep them open for 60s.
        cmd.args([
            "-c",
            &format!("sleep 60 & echo $! > '{}'; echo ok", file.display()),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        let started = Instant::now();
        let out = output_within(&mut cmd, Duration::from_secs(20))
            .await
            .expect("returns when the child exits, not at the limit")
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(out.status.success());
        assert_eq!(out.stdout, b"ok\n");
        let gc = read_pid(&file).await;
        assert_gone(&[gc], Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn output_within_collects_output_and_ends_the_group_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = crate::harness::scrubbed_command("sh", dir.path());
        cmd.args(["-c", "echo out; echo err >&2; exit 3"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = output_within(&mut cmd, Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"out\n");
        assert_eq!(out.stderr, b"err\n");

        let file = dir.path().join("gc.pid");
        let mut cmd = crate::harness::scrubbed_command("sh", dir.path());
        cmd.args([
            "-c",
            &format!("sleep 60 & echo $! > '{}'; wait", file.display()),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        let timed_out = output_within(&mut cmd, Duration::from_millis(300)).await;
        assert!(timed_out.is_err());
        let gc = read_pid(&file).await;
        assert_gone(&[gc], Duration::from_secs(5)).await;
    }
}
