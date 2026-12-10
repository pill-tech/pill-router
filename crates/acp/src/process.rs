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

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

/// How often a shutdown checks whether the process group has exited.
#[cfg(unix)]
const POLL: Duration = Duration::from_millis(20);
/// Bound on reaping the direct child once it has been killed.
const REAP_TIMEOUT: Duration = Duration::from_secs(2);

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
    pub async fn shutdown(&mut self, grace: Duration) {
        #[cfg(unix)]
        let snapshot = match (self.pgid, self.inner.id()) {
            (Some(_), Some(pid)) => tree::descendants(pid).await,
            _ => Vec::new(),
        };
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            use rustix::process::{Signal, kill_process_group};
            let _ = kill_process_group(pgid, Signal::TERM);
            let deadline = tokio::time::Instant::now() + grace;
            loop {
                // Reap the leader as soon as it exits: a zombie still counts
                // as a member of its group.
                let _ = self.inner.try_wait();
                if !tree::group_alive(pgid) {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    let _ = kill_process_group(pgid, Signal::KILL);
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
        }
        if !matches!(self.inner.try_wait(), Ok(Some(_))) {
            let _ = self.inner.start_kill();
            let _ = tokio::time::timeout(REAP_TIMEOUT, self.inner.wait()).await;
        }
        #[cfg(unix)]
        tree::terminate(&snapshot, grace).await;
    }

    /// Wait for the child to exit and collect its output (like
    /// [`Command::output`], for a child spawned with piped stdout/stderr).
    /// The process group is ended once the child exits; on error or a
    /// dropped future, [`Drop`] ends it.
    pub async fn output(mut self) -> std::io::Result<Output> {
        let mut stdout = self.inner.stdout.take();
        let mut stderr = self.inner.stderr.take();
        let read_out = async {
            let mut buf = Vec::new();
            if let Some(s) = stdout.as_mut() {
                s.read_to_end(&mut buf).await?;
            }
            Ok::<_, std::io::Error>(buf)
        };
        let read_err = async {
            let mut buf = Vec::new();
            if let Some(s) = stderr.as_mut() {
                s.read_to_end(&mut buf).await?;
            }
            Ok::<_, std::io::Error>(buf)
        };
        let (status, out, err) = tokio::join!(self.inner.wait(), read_out, read_err);
        Ok(Output {
            status: status?,
            stdout: out?,
            stderr: err?,
        })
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

    #[cfg(target_os = "linux")]
    fn proc_stats() -> Vec<(i32, Stat)> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter_map(|d| d.file_name().to_str()?.parse::<i32>().ok())
            .filter_map(|pid| {
                let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                Some((pid, parse_stat(&stat)?))
            })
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
    /// exited member that nobody has reaped yet (a zombie) does not count.
    pub(super) fn group_alive(pgid: Pid) -> bool {
        if test_kill_process_group(pgid).is_err() {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let stats = proc_stats();
            if !stats.is_empty() {
                let g = pgid.as_raw_pid();
                return stats.iter().any(|(_, s)| s.pgrp == g && !s.exited());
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
        let Ok(out) = ps().args(["-A", "-o", "pid=,ppid=,lstart="]).output().await else {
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
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            return parse_stat(&stat).filter(|s| !s.exited()).map(|s| s.start);
        }
        let out = ps()
            .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
            .output()
            .await
            .ok()?;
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
            Target::Group(g) => group_alive(g),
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
