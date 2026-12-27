//! `pill-router upgrade`: hot swap with zero refused connections and zero
//! failed requests (fresh connects and pooled keep-alive ones), the commit
//! handshake (a new process that misses its deadline never takes over),
//! rollback on a failed new process, refusal of a pending migration or a
//! bind change, stale PID files, and `--hard`; the swap drain
//! (`server.swap_drain_timeout_secs`) a slow harness reply finishes in, the
//! retryable `503` for one it cuts, and a stop that cuts a long swap drain
//! short; the log lines and `shutdown_cut` rows of the requests still running
//! as a process exits; what a process killed as it drains leaves behind; the
//! config file, which both processes of a swap follow and neither undoes.
#![cfg(unix)]

mod common;

use axum::Router;
use axum::body::Body;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use parking_lot::Mutex;
use pill_router_core::storage::DataDirLock;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const BIN: &str = env!("CARGO_BIN_EXE_pill-router");
const SLOW_CHUNKS: usize = 20;
const SLOW_EVERY: Duration = Duration::from_millis(250);
/// `gpt-long`: [`LONG_CHUNKS`] chunks [`SLOW_EVERY`] apart (~15 s), well
/// past a slow debug upgrade under load, inside `drain_timeout_secs`.
const LONG_CHUNKS: usize = 60;

/// A mock OpenAI-compatible upstream that streams: `gpt-slow` sends
/// [`SLOW_CHUNKS`] chunks [`SLOW_EVERY`] apart (~5 s), `gpt-long`
/// [`LONG_CHUNKS`] (~15 s), `gpt-fast` three chunks at once. `gpt-hang`
/// streams one chunk and never ends, `gpt-hang-json` never answers, and each
/// `gpt-gate-*` answers once it gets a permit of the gate, first come first
/// served. The counter counts the requests for any but `gpt-slow` and
/// `gpt-fast` it has got. `gpt-hang-paid` and `gpt-gate-paid` are on a priced
/// provider.
/// Listing the models (a catalogue pass) counts too and never answers.
async fn streaming_upstream() -> (SocketAddr, Arc<AtomicUsize>, Arc<Semaphore>) {
    let held = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Semaphore::new(0));
    let (started, opened) = (held.clone(), gate.clone());
    let listed = held.clone();
    let list = get(move || async move {
        listed.fetch_add(1, Ordering::SeqCst);
        std::future::pending::<()>().await;
    });
    let app = Router::new().route("/v1/models", list).route(
        "/v1/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let (started, opened) = (started.clone(), opened.clone());
            async move {
                let model = body["model"].as_str().unwrap_or_default().to_string();
                if model == "gpt-hang-json" {
                    started.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                }
                if model.starts_with("gpt-gate-") {
                    started.fetch_add(1, Ordering::SeqCst);
                    opened.acquire().await.unwrap().forget();
                    let reply = json!({
                        "id": "chatcmpl-up", "object": "chat.completion", "model": model,
                        "choices": [{"index": 0, "finish_reason": "stop",
                                     "message": {"role": "assistant", "content": "let through"}}],
                        "usage": {"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000}
                    });
                    return axum::Json(reply).into_response();
                }
                let (n, every) = match model.as_str() {
                    "gpt-slow" => (SLOW_CHUNKS, SLOW_EVERY),
                    "gpt-long" => {
                        started.fetch_add(1, Ordering::SeqCst);
                        (LONG_CHUNKS, SLOW_EVERY)
                    }
                    "gpt-hang" | "gpt-hang-paid" => {
                        started.fetch_add(1, Ordering::SeqCst);
                        (1, Duration::MAX)
                    }
                    _ => (3, Duration::ZERO),
                };
                let stream = futures::stream::unfold(0usize, move |i| {
                    let model = model.clone();
                    async move {
                        if i > n {
                            return None;
                        }
                        if i > 0 && !every.is_zero() {
                            tokio::time::sleep(every).await;
                        }
                        let frame = if i == n {
                            "data: [DONE]\n\n".to_string()
                        } else {
                            let chunk = json!({
                                "id": "chatcmpl-up",
                                "object": "chat.completion.chunk",
                                "model": model,
                                "choices": [{"index": 0, "delta": {"content": format!("c{i} ")}, "finish_reason": null}],
                                "usage": {"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000}
                            });
                            format!("data: {chunk}\n\n")
                        };
                        Some((Ok::<_, std::io::Error>(frame), i + 1))
                    }
                });
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, held, gate)
}

fn config_text(data: &Path, upstream: SocketAddr, bind: &str) -> String {
    format!(
        r#"
[server]
bind = "{bind}"
data_dir = {data:?}
drain_timeout_secs = 30

[pollers]
enabled = false
anthropic_base_url = "http://127.0.0.1:9"
openai_base_url = "http://127.0.0.1:9"
antigravity_quota_base_url = "http://127.0.0.1:9"

[[api_providers]]
id = "mock"
dialect = "openai_chat"
base_url = "http://{upstream}/v1"
api_keys = ["sk-mock-upgrade-0123456789"]

[[models]]
model = "gpt-slow"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["mock"] }}

[[models]]
model = "gpt-fast"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["mock"] }}

[[models]]
model = "gpt-long"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["mock"] }}
{held}"#,
        data = data.display().to_string(),
        held = [
            "gpt-hang",
            "gpt-hang-json",
            "gpt-gate-early",
            "gpt-gate-late"
        ]
        .map(|m| format!(
            "\n[[models]]\nmodel = \"{m}\"\n[[models.tiers]]\n\
             target = {{ kind = \"api_provider_pool\", providers = [\"mock\"] }}\n"
        ))
        .concat(),
    )
}

/// A command with none of the supervisor, socket-activation or secret
/// variables the test runner may carry, and outside any systemd service
/// (whatever service runs the test runner).
fn clean(cmd: &mut Command) -> &mut Command {
    cmd.env("PILL_ROUTER_TEST_CGROUP", "0::/\n");
    for k in [
        "NOTIFY_SOCKET",
        "INVOCATION_ID",
        "SYSTEMD_EXEC_PID",
        "XPC_SERVICE_NAME",
        "LISTEN_FDS",
        "LISTEN_PID",
        "LISTEN_FDNAMES",
        "PILL_ROUTER_UPGRADE_FROM",
        "PILL_ROUTER_CONFIG",
        "PILL_ROUTER_PORTAL_PASSWORD",
        "PILL_ROUTER_PORTAL_PASSWORD_FILE",
        "PILL_ROUTER_MASTER_KEY",
    ] {
        cmd.env_remove(k);
    }
    cmd
}

fn alive(pid: u32) -> bool {
    // A zombie (exited, not yet reaped by its new parent) counts as gone.
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next());
        return state.is_some_and(|s| s != "Z" && s != "X");
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn kill(pid: u32, sig: &str) {
    let _ = Command::new("kill")
        .args([sig, &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

/// A stand-in for systemd's notify socket: every notification the routers
/// send, in order. Reading a `BARRIER=1` drops its descriptor, which is the
/// answer the sender waits for.
struct NotifyLog {
    path: PathBuf,
    messages: Arc<Mutex<Vec<String>>>,
}

impl NotifyLog {
    fn bind(dir: &Path) -> NotifyLog {
        let path = dir.join("notify.sock");
        let sock = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        let messages: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = messages.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = sock.recv(&mut buf) {
                seen.lock()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
            }
        });
        NotifyLog { path, messages }
    }

    fn all(&self) -> Vec<String> {
        self.messages.lock().clone()
    }

    fn count(&self, needle: &str) -> usize {
        self.all()
            .iter()
            .filter(|m| m.lines().any(|l| l == needle))
            .count()
    }
}

/// One router under test, in its own directory.
struct Site {
    dir: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    log: PathBuf,
    /// Processes this test started (directly or through an upgrade).
    pids: Arc<Mutex<Vec<u32>>>,
    first: Option<Child>,
    notify: NotifyLog,
    /// Extra variables for the first router (its upgrades inherit them).
    env: Vec<(String, String)>,
    /// Requests the upstream holds or has held (see [`streaming_upstream`]).
    held: Arc<AtomicUsize>,
    /// Lets one `gpt-gate-*` request answer per permit.
    gate: Arc<Semaphore>,
    /// See [`Site::gated`].
    prepare_gate: Option<PathBuf>,
    /// The router's binary, as it is started and looked up for an upgrade.
    bin: PathBuf,
}

impl Site {
    async fn new() -> Site {
        Site::with_bind("127.0.0.1:0").await
    }

    async fn with_bind(bind: &str) -> Site {
        // Built on demand: before any test's clock starts, as every other
        // test waits here too, and not beside one that already runs.
        common::mock_bin();
        let (upstream, held, gate) = streaming_upstream().await;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let config = dir.path().join("pill-router.toml");
        std::fs::write(&config, config_text(&data, upstream, bind)).unwrap();
        let log = dir.path().join("router.log");
        let notify = NotifyLog::bind(dir.path());
        Site {
            config,
            data,
            log,
            dir,
            pids: Arc::default(),
            first: None,
            notify,
            env: Vec::new(),
            held,
            gate,
            prepare_gate: None,
            bin: BIN.into(),
        }
    }

    fn spawn(&self) -> Child {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        let child = clean(&mut Command::new(&self.bin))
            .current_dir(self.dir.path())
            .arg("--config")
            .arg(&self.config)
            .arg("serve")
            .env("PILL_ROUTER_LOG", "info")
            // As under a `Type=notify` unit: the routers report to systemd
            // and hand the main PID over.
            .env("NOTIFY_SOCKET", &self.notify.path)
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.pids.lock().push(child.id());
        child
    }

    async fn start(&mut self) -> (u32, SocketAddr) {
        let child = self.spawn();
        let pid = child.id();
        self.first = Some(child);
        let addr = self.wait_serving(|p| p == pid).await;
        (pid, addr)
    }

    fn pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.data.join("private").join("router.pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// The recorded address as written.
    fn recorded_addr(&self) -> Option<String> {
        std::fs::read_to_string(self.data.join("private").join("listen.addr"))
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// The recorded address, as a client reaches it (a wildcard bind on
    /// loopback).
    fn addr(&self) -> Option<SocketAddr> {
        let mut addr: SocketAddr = self.recorded_addr()?.parse().ok()?;
        if addr.ip().is_unspecified() {
            addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
        }
        Some(addr)
    }

    /// Wait until a router whose PID passes `which` answers `/healthz`.
    async fn wait_serving(&self, which: impl Fn(u32) -> bool) -> SocketAddr {
        let client = reqwest::Client::new();
        for _ in 0..600 {
            if let (Some(pid), Some(addr)) = (self.pid(), self.addr())
                && which(pid)
                && alive(pid)
                && client
                    .get(format!("http://{addr}/healthz"))
                    .send()
                    .await
                    .is_ok_and(|r| r.status().is_success())
            {
                return addr;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("router never served\n{}", self.log_text());
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The log without terminal colour codes, so `key=value` fields match.
    fn plain_log(&self) -> String {
        let log = self.log_text();
        let mut out = String::with_capacity(log.len());
        let mut chars = log.chars();
        while let Some(c) = chars.next() {
            if c == '\u{1b}' {
                // `ESC [ ... m`
                for c in chars.by_ref() {
                    if c == 'm' {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    async fn upgrade(&self, args: &[&str]) -> Output {
        let config = self.config.clone();
        let cwd = self.dir.path().to_path_buf();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        tokio::task::spawn_blocking(move || {
            clean(&mut Command::new(BIN))
                .current_dir(cwd)
                .arg("--config")
                .arg(&config)
                .arg("upgrade")
                .args(&args)
                .output()
                .unwrap()
        })
        .await
        .unwrap()
    }

    /// Wait for `pid` to be gone (reaping it when it is our child).
    async fn wait_gone(&mut self, pid: u32, within: Duration) -> bool {
        let until = Instant::now() + within;
        while Instant::now() < until {
            if let Some(c) = self.first.as_mut()
                && c.id() == pid
                && c.try_wait().unwrap().is_some()
            {
                return true;
            }
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }
}

impl Site {
    /// A router with these swap and stop drains.
    async fn drains(swap_drain_secs: u64, drain_secs: u64) -> Site {
        let site = Site::new().await;
        let text = std::fs::read_to_string(&site.config).unwrap().replace(
            "drain_timeout_secs = 30\n",
            &format!(
                "drain_timeout_secs = {drain_secs}\nswap_drain_timeout_secs = {swap_drain_secs}\n"
            ),
        );
        std::fs::write(&site.config, text).unwrap();
        site
    }

    /// A router whose `claude-opus-5-5` is served by one Claude Code account
    /// (`cc-1`) on the mock ACP harness, with these swap and stop drains.
    async fn harness(swap_drain_secs: u64, drain_secs: u64) -> Site {
        let site = Site::drains(swap_drain_secs, drain_secs).await;
        let text = std::fs::read_to_string(&site.config).unwrap();
        // No credential: health only flags the account, and probes nothing.
        let text = format!(
            r#"{text}
[health]
enforce = false
probe = false

[harness.binaries.claude_code]
path = {bin:?}
args = ["--mock-ag-pidfile", {pidfile:?}]

[[accounts]]
id = "cc-1"
provider = "claude_code"

[[models]]
model = "claude-opus-5-5"
[[models.tiers]]
target = {{ kind = "subscription_pool", provider = "claude_code" }}
"#,
            bin = common::mock_bin(),
            pidfile = site.dir.path().join("harness.pid").display().to_string(),
        );
        std::fs::write(&site.config, text).unwrap();
        site
    }

    /// `cc-1`'s harness home, where the mock harness reads its mode.
    fn harness_home(&self) -> PathBuf {
        let home = self.data.join("homes").join("claude_code").join("cc-1");
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    /// Wait until the mock harness has a turn in flight.
    async fn wait_prompt(&self) {
        let log = self.harness_home().join("mock-methods.log");
        let until = Instant::now() + Duration::from_secs(60);
        while !std::fs::read_to_string(&log).is_ok_and(|l| l.contains("session/prompt")) {
            assert!(
                Instant::now() < until,
                "the harness never got the turn\n{}",
                self.log_text()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A non-streaming harness turn: `(status, retry-after, body)`.
fn harness_turn(addr: SocketAddr) -> tokio::task::JoinHandle<(u16, Option<String>, String)> {
    tokio::spawn(async move {
        let r = reqwest::Client::new()
            .post(format!("http://{addr}/v1/chat/completions"))
            .timeout(Duration::from_secs(120))
            .json(&json!({"model": "claude-opus-5-5", "stream": false,
                          "messages": [{"role": "user", "content": "slow one"}]}))
            .send()
            .await
            .expect("an answer, never a cut connection");
        let status = r.status().as_u16();
        let retry = r
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_string());
        (status, retry, r.text().await.unwrap_or_default())
    })
}

impl Drop for Site {
    fn drop(&mut self) {
        if self.prepare_gate.is_some() && std::thread::panicking() {
            eprintln!("the router's log:\n{}", self.log_text());
        }
        let mut pids = self.pids.lock().clone();
        pids.extend(self.pid());
        for pid in pids {
            if alive(pid) {
                kill(pid, "-KILL");
            }
        }
        if let Some(c) = self.first.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // The new process of a swap not finished is in no PID file yet. Read
        // after the old one is gone, which starts no other then. Its number
        // comes from the log, so it may be another process's by now.
        for pid in self.new_pids() {
            if self.runs(pid) {
                kill(pid, "-KILL");
            }
        }
    }
}

/// Requests sent in a loop during an upgrade that must all succeed: some
/// on a fresh connection each (what a closed listener would refuse), some
/// on pooled keep-alive connections, as gateways and SDKs send them (what
/// closing a connection under a client would fail).
struct Probes {
    stop: Arc<AtomicBool>,
    ok: Arc<AtomicUsize>,
    failures: Arc<Mutex<Vec<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Probes {
    fn start(addr: SocketAddr) -> Probes {
        let stop = Arc::new(AtomicBool::new(false));
        let ok = Arc::new(AtomicUsize::new(0));
        let failures: Arc<Mutex<Vec<String>>> = Arc::default();
        // No keep-alive: every request is a new connect.
        let fresh = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        // reqwest's default pool: requests reuse idle connections.
        let pooled = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let mut tasks = Vec::new();
        // 0: fresh stream; 1-2: fresh healthz; 3-5: pooled stream (POST);
        // 6: pooled healthz.
        for n in 0..7 {
            let client = if n < 3 { fresh.clone() } else { pooled.clone() };
            let (stop, ok, failures) = (stop.clone(), ok.clone(), failures.clone());
            tasks.push(tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    let r = if n == 0 || (3..=5).contains(&n) {
                        // A short stream through the proxy.
                        chat(&client, addr, "gpt-fast").await.and_then(|body| {
                            if body.contains("[DONE]") {
                                Ok(())
                            } else {
                                Err(format!("stream cut short: {body:?}"))
                            }
                        })
                    } else {
                        match client.get(format!("http://{addr}/healthz")).send().await {
                            Ok(r) if r.status().is_success() => Ok(()),
                            Ok(r) => Err(format!("healthz {}", r.status())),
                            Err(e) => Err(format!("healthz: {e:?}")),
                        }
                    };
                    match r {
                        Ok(()) => {
                            ok.fetch_add(1, Ordering::SeqCst);
                        }
                        Err(e) => failures.lock().push(format!("probe {n}: {e}")),
                    }
                    // Pooled probes go again at once: a connection is idle
                    // only for an instant, the race a server close loses.
                    if n < 3 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
            }));
        }
        Probes {
            stop,
            ok,
            failures,
            tasks,
        }
    }

    /// Successful probes so far.
    fn ok_now(&self) -> usize {
        self.ok.load(Ordering::SeqCst)
    }

    /// Wait (up to `within`) until `n` more probes than `since` succeeded.
    async fn wait_ok(&self, since: usize, n: usize, within: Duration) {
        let until = Instant::now() + within;
        while self.ok_now() < since + n {
            assert!(
                Instant::now() < until,
                "probes did not get {n} answers within {within:?}: {:?}",
                self.failures.lock()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stop; `(succeeded, failures)`.
    async fn finish(self) -> (usize, Vec<String>) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.tasks {
            t.await.unwrap();
        }
        (self.ok.load(Ordering::SeqCst), self.failures.lock().clone())
    }
}

async fn chat(client: &reqwest::Client, addr: SocketAddr, model: &str) -> Result<String, String> {
    let r = client
        .post(format!("http://{addr}/v1/chat/completions"))
        .json(&json!({"model": model, "stream": true,
                      "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .map_err(|e| format!("{model}: {e:?}"))?;
    let status = r.status();
    let body = r.text().await.map_err(|e| format!("{model} body: {e:?}"))?;
    if !status.is_success() {
        return Err(format!("{model}: {status} {body}"));
    }
    Ok(body)
}

/// A long stream started before the upgrade, on its own keep-alive client.
fn slow_stream(addr: SocketAddr) -> tokio::task::JoinHandle<Result<String, String>> {
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        chat(&client, addr, "gpt-slow").await
    })
}

fn text(o: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hot_swap_refuses_nothing_and_the_old_stream_finishes() {
    let mut site = Site::new().await;
    let (old, addr) = site.start().await;
    let probes = Probes::start(addr);
    let slow = slow_stream(addr);
    // Let the probes and the stream get going on the old process.
    tokio::time::sleep(Duration::from_millis(600)).await;

    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let new = site.pid().unwrap();
    assert_ne!(new, old, "the PID did not change");
    assert!(alive(new));
    // Keep probing the new process for a moment.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The stream that started on the old process completes there.
    let body = slow
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\n{}", site.log_text()));
    for i in 0..SLOW_CHUNKS {
        assert!(
            body.contains(&format!("c{i} ")),
            "chunk {i} missing: {body}"
        );
    }
    assert!(body.contains("[DONE]"), "{body}");
    let (ok, failures) = probes.finish().await;
    assert!(
        failures.is_empty(),
        "{} of {} requests failed: {failures:#?}\n{}",
        failures.len(),
        ok + failures.len(),
        site.log_text()
    );
    assert!(ok > 50, "too few probes ran: {ok}");

    // The old process drained and exited 0.
    assert!(
        site.wait_gone(old, Duration::from_secs(40)).await,
        "old process still running"
    );
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert!(status.success(), "old exited {status}\n{}", site.log_text());
    // The new process owns the lock, the PID file and the address file.
    let lock = std::fs::read_to_string(site.data.join("pill-router.lock")).unwrap();
    assert_eq!(lock.trim(), new.to_string());
    assert_eq!(site.addr(), Some(addr));
    let log = site.log_text();
    for line in [
        "upgrade: child ready",
        "upgrade: released",
        "upgrade: serving",
        "upgrade: old drained",
    ] {
        assert!(log.contains(line), "no {line:?} in the log\n{log}");
    }
    eprintln!("upgrade timeline: {}", stdout.trim());
    eprintln!("probes: {ok} requests, 0 failed");

    // A second hot swap from the new process works the same way.
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let third = site.pid().unwrap();
    assert_ne!(third, new);
    site.wait_serving(|p| p == third).await;
    assert!(site.wait_gone(new, Duration::from_secs(40)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_new_process_rolls_back_without_a_failed_request() {
    let mut site = Site::new().await;
    let (old, addr) = site.start().await;
    let probes = Probes::start(addr);
    tokio::time::sleep(Duration::from_millis(300)).await;

    // A config edit the router refuses (the running one keeps its last
    // good config): the new process fails its checks.
    let good = std::fs::read_to_string(&site.config).unwrap();
    std::fs::write(
        &site.config,
        format!("{good}\n[[accounts]]\nid = \"x\"\nprovider = \"antigravity\"\nhttp_oauth_enabled = true\n"),
    )
    .unwrap();
    let out = site.upgrade(&[]).await;
    std::fs::write(&site.config, &good).unwrap();
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("router {old} keeps serving")),
        "{}",
        text(&out)
    );
    assert!(err.contains("the new process failed"), "{}", text(&out));

    tokio::time::sleep(Duration::from_millis(500)).await;
    let (ok, failures) = probes.finish().await;
    assert!(failures.is_empty(), "{failures:#?}\n{}", site.log_text());
    assert!(ok > 20, "too few probes ran: {ok}");
    assert_eq!(site.pid(), Some(old));
    assert!(site.first.as_mut().unwrap().try_wait().unwrap().is_none());
    assert!(site.log_text().contains("upgrade: rolled back"));
    // The old process still holds the lock and upgrades fine afterwards.
    let lock = std::fs::read_to_string(site.data.join("pill-router.lock")).unwrap();
    assert_eq!(lock.trim(), old.to_string());
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    assert_ne!(site.pid(), Some(old));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_migration_needs_hard_and_hard_restarts() {
    let mut site = Site::new().await;
    let (old, addr) = site.start().await;
    // The new binary would apply a migration the database lacks: undo the
    // self-contained usage study migration (v7), which a start re-applies.
    let conn =
        rusqlite::Connection::open(site.data.join("private").join("pill-router.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    let latest: i64 = 7;
    conn.execute_batch(
        "DROP TABLE IF EXISTS quota_history; DROP TABLE IF EXISTS lease_ledger; \
         DELETE FROM schema_migrations WHERE version = 7;",
    )
    .unwrap();
    drop(conn);

    let probes = Probes::start(addr);
    let out = site.upgrade(&[]).await;
    let (_, failures) = probes.finish().await;
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("pending database migration"), "{}", text(&out));
    assert!(err.contains(&format!("v{latest}")), "{}", text(&out));
    assert!(err.contains("--hard"), "{}", text(&out));
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(site.pid(), Some(old));

    // `--hard`: today's stop-then-start. A stand-in supervisor starts the
    // router again once it exits.
    let mut first = site.first.take().unwrap();
    let respawned = Arc::new(Mutex::new(None::<Child>));
    let supervisor = {
        let respawned = respawned.clone();
        let site_spawn = SpawnSpec {
            dir: site.dir.path().to_path_buf(),
            config: site.config.clone(),
            log: site.log.clone(),
            pids: site.pids.clone(),
        };
        std::thread::spawn(move || {
            let status = first.wait().unwrap();
            *respawned.lock() = Some(site_spawn.spawn());
            status
        })
    };
    let out = site.upgrade(&["--hard", "--timeout", "60"]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("refused until the new process is up"),
        "{stdout}"
    );
    let status = supervisor.join().unwrap();
    assert!(status.success(), "old exited {status}");
    let new = site.pid().unwrap();
    assert_ne!(new, old);
    site.wait_serving(|p| p == new).await;
    // The new process applied the migration at start.
    let conn =
        rusqlite::Connection::open(site.data.join("private").join("pill-router.db")).unwrap();
    let back: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = ?1",
            [latest],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(back, 1);
    site.first = respawned.lock().take();
}

/// What a stand-in supervisor needs to start the router again.
struct SpawnSpec {
    dir: PathBuf,
    config: PathBuf,
    log: PathBuf,
    pids: Arc<Mutex<Vec<u32>>>,
}

impl SpawnSpec {
    fn spawn(&self) -> Child {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        let child = clean(&mut Command::new(BIN))
            .current_dir(&self.dir)
            .arg("--config")
            .arg(&self.config)
            .arg("serve")
            .env("PILL_ROUTER_LOG", "info")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.pids.lock().push(child.id());
        child
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_upgrade_signal_during_one_is_refused() {
    let mut site = Site::new().await;
    let (old, addr) = site.start().await;
    // A long stream keeps the old process draining for seconds after the
    // handover, so the second signal surely lands while it is busy.
    let slow = slow_stream(addr);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first = {
        let config = site.config.clone();
        let cwd = site.dir.path().to_path_buf();
        tokio::task::spawn_blocking(move || {
            clean(&mut Command::new(BIN))
                .current_dir(cwd)
                .arg("--config")
                .arg(&config)
                .arg("upgrade")
                .output()
                .unwrap()
        })
    };
    // Wait until the first one has started a new process.
    let private = site.data.join("private");
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let started = std::fs::read_dir(&private).unwrap().flatten().any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("upgrade-") && n.ends_with(".status")
        });
        if started {
            break;
        }
        assert!(Instant::now() < until, "the first upgrade never started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let nonce = "0123456789abcdef0123456789abcdef";
    std::fs::write(
        private.join(format!("upgrade-{nonce}.request")),
        json!({"nonce": nonce, "timeout_secs": 60}).to_string(),
    )
    .unwrap();
    kill(old, "-USR2");
    let status_file = private.join(format!("upgrade-{nonce}.status"));
    let until = Instant::now() + Duration::from_secs(10);
    let status: Value = loop {
        if let Ok(t) = std::fs::read_to_string(&status_file)
            && let Ok(v) = serde_json::from_str::<Value>(&t)
        {
            break v;
        }
        assert!(
            Instant::now() < until,
            "the second signal was not answered\n{}",
            site.log_text()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status["phase"], "refused", "{status}");
    assert!(
        status["error"]
            .as_str()
            .unwrap()
            .contains("already running"),
        "{status}"
    );
    let out = first.await.unwrap();
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    assert!(site.log_text().contains("ignoring SIGUSR2"));
    // Exactly one new process took over.
    let new = site.pid().unwrap();
    assert_ne!(new, old);
    assert!(slow.await.unwrap().unwrap().contains("[DONE]"));
    assert!(site.wait_gone(old, Duration::from_secs(40)).await);
    assert_eq!(site.pid(), Some(new));
    let log = site.log_text();
    assert_eq!(
        log.matches("upgrade: started the new process").count(),
        1,
        "{log}"
    );
}

#[tokio::test]
async fn upgrade_without_a_running_router_says_so() {
    let site = Site::new().await;
    for args in [&[][..], &["--hard"][..]] {
        let out = site.upgrade(args).await;
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("no router is running"), "{args:?}: {err}");
    }
}

/// A `router.pid` left by a router that died (its PID now another
/// process's) with no router holding the data-dir lock: nothing is
/// signalled, and the command says no router runs.
#[tokio::test]
async fn a_stale_pid_file_is_never_signalled() {
    let site = Site::new().await;
    let private = site.data.join("private");
    std::fs::create_dir_all(&private).unwrap();
    // The recycled PID: a process that SIGUSR2 or SIGTERM would end.
    let mut bystander = Command::new("sleep").arg("60").spawn().unwrap();
    let pid = bystander.id().to_string();
    std::fs::write(private.join("router.pid"), &pid).unwrap();
    // The dead router's lockfile names it too, but nobody holds the lock.
    std::fs::write(site.data.join("pill-router.lock"), format!("{pid}\n")).unwrap();
    for args in [&[][..], &["--hard"][..]] {
        let out = site.upgrade(args).await;
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("no router is running"),
            "{args:?}: {}",
            text(&out)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "{args:?} signalled process {pid}"
        );
    }
    let _ = bystander.kill();
    let _ = bystander.wait();
}

/// Wait for a hot swap to report one of `phases`; scans the status files of
/// whatever upgrade runs (a fast swap can pass a phase between two reads).
async fn wait_phase(private: &Path, phases: &[&str], within: Duration) {
    let until = Instant::now() + within;
    loop {
        let seen = std::fs::read_dir(private).unwrap().flatten().any(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            n.starts_with("upgrade-")
                && n.ends_with(".status")
                && std::fs::read_to_string(e.path())
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .is_some_and(|v| phases.iter().any(|p| v["phase"] == *p))
        });
        if seen {
            return;
        }
        assert!(Instant::now() < until, "no upgrade reached {phases:?}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Keep-alive clients (reqwest's default pool, as gateways and SDKs) see no
/// failed request across back-to-back swaps, including a stream that starts
/// on a reused connection just as the old process stops accepting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pooled_keep_alive_requests_survive_back_to_back_swaps() {
    let mut site = Site::new().await;
    let (first, addr) = site.start().await;
    let probes = Probes::start(addr);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let private = site.data.join("private");
    let mut olds = vec![first];
    for round in 0..3 {
        let old = site.pid().unwrap();
        // A pooled client with one warm connection to the current process.
        let client = reqwest::Client::new();
        let warm = chat(&client, addr, "gpt-fast").await.unwrap();
        assert!(warm.contains("[DONE]"), "{warm}");
        let upgrade = {
            let config = site.config.clone();
            let cwd = site.dir.path().to_path_buf();
            tokio::task::spawn_blocking(move || {
                clean(&mut Command::new(BIN))
                    .current_dir(cwd)
                    .arg("--config")
                    .arg(&config)
                    .arg("upgrade")
                    .output()
                    .unwrap()
            })
        };
        // `ready` is written just before the old process releases: the
        // stream goes out on the reused connection as it stops accepting
        // (or, after a faster swap, while it drains).
        wait_phase(
            &private,
            &["ready", "released", "prepared", "serving"],
            Duration::from_secs(30),
        )
        .await;
        let stream = {
            let client = client.clone();
            tokio::spawn(async move { chat(&client, addr, "gpt-slow").await })
        };
        let out = upgrade.await.unwrap();
        assert!(
            out.status.success(),
            "round {round}: {}\n{}",
            text(&out),
            site.log_text()
        );
        let body = stream
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("round {round}: {e}\n{}", site.log_text()));
        for i in 0..SLOW_CHUNKS {
            assert!(
                body.contains(&format!("c{i} ")),
                "round {round}: chunk {i} missing: {body}"
            );
        }
        // The same pooled client goes on, now to the new process.
        let after = chat(&client, addr, "gpt-fast").await.unwrap();
        assert!(after.contains("[DONE]"), "{after}");
        let new = site.pid().unwrap();
        assert_ne!(new, old, "round {round}: the PID did not change");
        olds.push(new);
    }
    let (ok, failures) = probes.finish().await;
    assert!(
        failures.is_empty(),
        "{} of {} requests failed: {failures:#?}\n{}",
        failures.len(),
        ok + failures.len(),
        site.log_text()
    );
    assert!(ok > 100, "too few probes ran: {ok}");
    let current = olds.pop().unwrap();
    for old in olds {
        assert!(
            site.wait_gone(old, Duration::from_secs(40)).await,
            "old process {old} still running\n{}",
            site.log_text()
        );
    }
    assert!(alive(current));
    // Each swap: the old process moved the main PID (confirmed with a
    // barrier) before the new one said it was ready.
    let messages = site.notify.all();
    assert_eq!(site.notify.count("READY=1"), 4, "{messages:#?}");
    assert_eq!(site.notify.count("BARRIER=1"), 3, "{messages:#?}");
    eprintln!("pooled swaps: {ok} requests, 0 failed");
}

/// The deadline passes after `released` and before `prepared` (a slow
/// bootstrap): the new process is aborted before it commits. The old one
/// serves on, its PID and address files stay its own, no request fails,
/// and systemd never hears READY or a new main PID.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_process_that_misses_its_deadline_never_takes_over() {
    let mut site = Site::new().await;
    site.env
        .push(("PILL_ROUTER_TEST_PREPARE_DELAY_MS".into(), "8000".into()));
    let (old, addr) = site.start().await;
    let recorded = site.recorded_addr().unwrap();
    let probes = Probes::start(addr);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(site.notify.count("READY=1"), 1);

    let out = site.upgrade(&["--timeout", "5"]).await;
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("not prepared within 5 s"), "{}", text(&out));
    assert!(
        err.contains(&format!("router {old} keeps serving")),
        "{}",
        text(&out)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let new: u32 = stdout
        .split("as process ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no new PID in {stdout}"));

    tokio::time::sleep(Duration::from_millis(500)).await;
    let (ok, failures) = probes.finish().await;
    assert!(failures.is_empty(), "{failures:#?}\n{}", site.log_text());
    assert!(ok > 20, "too few probes ran: {ok}");
    // The old process serves on with its own files and lock.
    assert!(site.first.as_mut().unwrap().try_wait().unwrap().is_none());
    assert_eq!(site.pid(), Some(old));
    assert_eq!(site.recorded_addr().as_deref(), Some(recorded.as_str()));
    let lock = std::fs::read_to_string(site.data.join("pill-router.lock")).unwrap();
    assert_eq!(lock.trim(), old.to_string());
    assert!(!alive(new), "the aborted process {new} still runs");
    // Only the old process's own READY at start; no main PID moved.
    let messages = site.notify.all();
    assert_eq!(site.notify.count("READY=1"), 1, "{messages:#?}");
    assert!(
        !messages.iter().any(|m| m.contains("MAINPID=")),
        "{messages:#?}"
    );
    let log = site.log_text();
    assert!(log.contains("upgrade: rolled back"), "{log}");
    assert!(!log.contains("upgrade: this process serves now"), "{log}");
    // It still answers after the rollback.
    let body = chat(&reqwest::Client::new(), addr, "gpt-fast")
        .await
        .unwrap();
    assert!(body.contains("[DONE]"));
}

/// A hot swap keeps the listening socket, so the exposure guard follows
/// that socket: warnings name the address actually served, and a config
/// that moves the bind (here: a wildcard bind locked down to loopback) is
/// refused, pointing to `--hard`, instead of a new process that believes it
/// is loopback-only while it serves the network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bind_change_is_refused_and_the_guard_follows_the_served_socket() {
    let mut site = Site::with_bind("0.0.0.0:0").await;
    let (old, addr) = site.start().await;
    let served = site.recorded_addr().unwrap();
    let port = addr.port();
    assert_eq!(served, format!("0.0.0.0:{port}"));
    let warning = format!("non-loopback {served} with auth.api = none");
    assert!(site.log_text().contains(&warning), "{}", site.log_text());

    // No mismatch: the swap runs and the new process warns about the same
    // served address.
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    assert_ne!(new, old);
    site.wait_serving(|p| p == new).await;
    let log = site.log_text();
    assert_eq!(log.matches(&warning).count(), 2, "{log}");
    assert!(!log.contains("non-loopback 0.0.0.0:0 "), "{log}");

    // Locked down to loopback in the config: refused, the old socket stays.
    let text_now = std::fs::read_to_string(&site.config).unwrap();
    std::fs::write(
        &site.config,
        text_now.replace(
            "bind = \"0.0.0.0:0\"",
            &format!("bind = \"127.0.0.1:{port}\""),
        ),
    )
    .unwrap();
    let out = site.upgrade(&[]).await;
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("listens on {served}")),
        "{}",
        text(&out)
    );
    assert!(err.contains("upgrade --hard"), "{}", text(&out));
    assert_eq!(site.pid(), Some(new));
    assert!(alive(new));
}

/// What the old process logs once taking the main PID back gave up (here:
/// the stuck notify socket never answers its `BARRIER=1`, 5 s).
const TAKE_BACK_GAVE_UP: &str = "upgrade: could not take the service's main process back";

/// Under a systemd service whose manager never confirms the new main PID
/// (a stuck notify socket: `MAINPID=` is sent, `BARRIER=1` never answered),
/// the old process never commits: systemd would stop the unit with it, the
/// new process included. The new process is aborted; the old one serves on
/// with its own files and lock, and no request fails. It accepts again
/// before taking the main PID back (which waits on the stuck socket too).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unconfirmed_main_pid_in_a_service_is_never_committed_to() {
    let mut site = Site::new().await;
    let stuck_path = site.dir.path().join("stuck-notify.sock");
    let _stuck = std::os::unix::net::UnixDatagram::bind(&stuck_path).unwrap();
    site.env
        .push(("NOTIFY_SOCKET".into(), stuck_path.display().to_string()));
    site.env.push((
        "PILL_ROUTER_TEST_CGROUP".into(),
        "0::/system.slice/pill-router.service\n".into(),
    ));
    let (old, addr) = site.start().await;
    let recorded = site.recorded_addr().unwrap();
    let probes = Probes::start(addr);
    probes.wait_ok(0, 3, Duration::from_secs(30)).await;

    // Once the aborted new process is gone, the old one resumes; it accepts
    // again before taking the main PID back, which waits on the same stuck
    // socket (5 s) and then logs that it gave up. A request sent right then
    // is answered before that line: the order, not a latency bound, is the
    // claim (a loaded runner can be slow, never 5 s slow to accept).
    let private = site.data.join("private");
    let after_abort = async {
        let until = Instant::now() + Duration::from_secs(60);
        let new = loop {
            let new = std::fs::read_dir(&private)
                .unwrap()
                .flatten()
                .find_map(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    if !(n.starts_with("upgrade-") && n.ends_with(".status")) {
                        return None;
                    }
                    let v: Value =
                        serde_json::from_str(&std::fs::read_to_string(e.path()).ok()?).ok()?;
                    if v["phase"] != "prepared" {
                        return None;
                    }
                    v["new_pid"].as_u64()
                });
            if let Some(new) = new {
                break new as u32;
            }
            assert!(Instant::now() < until, "the new process was never prepared");
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        while alive(new) {
            assert!(
                Instant::now() < until,
                "the new process {new} was never stopped"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let fresh = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let sent = Instant::now();
        let r = fresh.get(format!("http://{addr}/healthz")).send().await;
        let latency = sent.elapsed();
        // Read right after the answer: the take-back must still be waiting.
        let gave_up_before = site.log_text().contains(TAKE_BACK_GAVE_UP);
        (
            latency,
            r.map(|r| r.status()).map_err(|e| e.to_string()),
            gave_up_before,
        )
    };
    let (out, (latency, healthz, gave_up_before)) = tokio::join!(site.upgrade(&[]), after_abort);
    assert!(
        healthz.as_ref().is_ok_and(|s| s.is_success()),
        "{healthz:?}"
    );
    assert!(
        !gave_up_before,
        "healthz after the abort ({latency:?}) was answered only after the main-PID take-back gave up: accepting waited for it\n{}",
        site.log_text()
    );
    // And the take-back did wait on the stuck socket (the order above is
    // not vacuous).
    let until = Instant::now() + Duration::from_secs(30);
    while !site.log_text().contains(TAKE_BACK_GAVE_UP) {
        assert!(
            Instant::now() < until,
            "the old process never logged {TAKE_BACK_GAVE_UP:?}\n{}",
            site.log_text()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("did not confirm"), "{}", text(&out));
    assert!(
        err.contains(&format!("router {old} keeps serving")),
        "{}",
        text(&out)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let new: u32 = stdout
        .split("as process ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("no new PID in {stdout}"));

    // The resumed old process answers the probes again.
    probes
        .wait_ok(probes.ok_now(), 3, Duration::from_secs(30))
        .await;
    let (ok, failures) = probes.finish().await;
    // Every probe matters: none may fail. (That they ran is shown by the two
    // `wait_ok` calls above, 3 answered each.)
    assert!(
        failures.is_empty(),
        "{failures:#?} ({ok} ok)\n{}",
        site.log_text()
    );
    assert!(site.first.as_mut().unwrap().try_wait().unwrap().is_none());
    assert_eq!(site.pid(), Some(old));
    assert_eq!(site.recorded_addr().as_deref(), Some(recorded.as_str()));
    let lock = std::fs::read_to_string(site.data.join("pill-router.lock")).unwrap();
    assert_eq!(lock.trim(), old.to_string());
    assert!(!alive(new), "the aborted process {new} still runs");
    let log = site.log_text();
    assert!(!log.contains("upgrade: this process serves now"), "{log}");
    let body = chat(&reqwest::Client::new(), addr, "gpt-fast")
        .await
        .unwrap();
    assert!(body.contains("[DONE]"));
}

/// Hot swap while a `gpt-long` stream keeps the old process draining;
/// returns the old and new PIDs and the stream.
async fn swap_mid_drain(
    site: &mut Site,
) -> (u32, u32, tokio::task::JoinHandle<Result<String, String>>) {
    let (old, addr) = site.start().await;
    // A ~15 s stream, so even a slow debug upgrade under load commits while
    // the old process still serves it; the upgrade starts only once the
    // upstream answers it (the old process has it in flight).
    let mut slow = tokio::spawn(async move {
        let client = reqwest::Client::new();
        chat(&client, addr, "gpt-long").await
    });
    let until = Instant::now() + Duration::from_secs(30);
    while site.held.load(Ordering::SeqCst) == 0 {
        // A request that failed before the upstream saw it: its own error,
        // not a 30 s wait that hides it.
        if slow.is_finished() {
            let r = (&mut slow).await;
            panic!(
                "the stream ended before it reached the upstream: {r:?}\n{}",
                site.log_text()
            );
        }
        assert!(
            Instant::now() < until,
            "the stream never reached the upstream\n{}",
            site.log_text()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    assert_ne!(new, old, "the PID did not change");
    assert!(
        alive(old),
        "the old process is not draining\n{}",
        site.log_text()
    );
    (old, new, slow)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_process_killed_mid_drain_makes_the_old_one_exit_non_zero() {
    let mut site = Site::new().await;
    let (old, new, slow) = swap_mid_drain(&mut site).await;
    kill(new, "-KILL");
    // The old process does not wait for its drain (the stream has seconds
    // left): it takes the main PID back and exits non-zero at once.
    assert!(
        site.wait_gone(old, Duration::from_secs(10)).await,
        "the old process still runs\n{}",
        site.log_text()
    );
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert!(
        !status.success(),
        "old exited {status}\n{}",
        site.log_text()
    );
    let body = slow.await.unwrap();
    assert!(
        !body.as_deref().unwrap_or_default().contains("[DONE]"),
        "the stream finished: the old process waited for its drain\n{}",
        site.log_text()
    );
    assert!(
        site.notify.count(&format!("MAINPID={old}")) >= 1,
        "the old process did not take the main PID back: {:?}",
        site.notify.all()
    );
    let log = site.log_text();
    assert!(
        log.contains("upgrade: the new process died while this one drained"),
        "{log}"
    );
    assert!(!log.contains("upgrade: old drained"), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_process_that_exits_cleanly_mid_drain_lets_the_old_one_finish() {
    let mut site = Site::new().await;
    let (old, new, slow) = swap_mid_drain(&mut site).await;
    // A clean exit (a stop, or a hot swap of its own) is not a crash.
    kill(new, "-TERM");
    let body = slow
        .await
        .unwrap()
        .unwrap_or_else(|e| panic!("{e}\n{}", site.log_text()));
    assert!(body.contains("[DONE]"), "{body}");
    assert!(
        site.wait_gone(old, Duration::from_secs(40)).await,
        "the old process still runs\n{}",
        site.log_text()
    );
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert!(status.success(), "old exited {status}\n{}", site.log_text());
    assert_eq!(
        site.notify.count(&format!("MAINPID={old}")),
        0,
        "{:?}",
        site.notify.all()
    );
    let log = site.log_text();
    assert!(
        log.contains("upgrade: the new process exited while this one drains; draining on"),
        "{log}"
    );
    assert!(!log.contains("cannot watch the new process"), "{log}");
    assert!(log.contains("upgrade: old drained"), "{log}");
}

/// A slow non-streaming harness reply (~5 s) in flight at a swap finishes on
/// the old process: the swap drain (8 s), not the stop drain (2 s), applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_non_streaming_reply_finishes_inside_the_swap_drain() {
    let mut site = Site::harness(8, 2).await;
    let home = site.harness_home();
    std::fs::write(home.join("mock-mode"), "slow").unwrap();
    std::fs::write(home.join("mock-slow-ms"), "2500").unwrap();
    let (old, addr) = site.start().await;
    let turn = harness_turn(addr);
    site.wait_prompt().await;
    let swapped = Instant::now();
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    assert_ne!(site.pid().unwrap(), old);
    let (status, _, body) = turn.await.unwrap();
    assert_eq!(status, 200, "{body}\n{}", site.log_text());
    assert!(body.contains("echo: slow one"), "{body}");
    // Past the 2 s stop drain: the old process still drained it.
    assert!(
        swapped.elapsed() > Duration::from_secs(2),
        "the reply came too early to prove anything: {:?}",
        swapped.elapsed()
    );
    assert!(
        site.wait_gone(old, Duration::from_secs(20)).await,
        "old process still running\n{}",
        site.log_text()
    );
    let log = site.plain_log();
    let drained = log
        .lines()
        .find(|l| l.contains("upgrade: old drained"))
        .unwrap_or_else(|| panic!("no old drained line\n{log}"));
    assert!(drained.contains("all_finished=true"), "{drained}");
    assert!(drained.contains(r#"deadline="swap""#), "{drained}");
    assert!(!log.contains("cut by the router's shutdown"), "{log}");
}

/// A harness reply still running at the swap drain's deadline is cut by the
/// router's own shutdown: the client gets a retryable 503, and the error
/// log blames no account.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_cut_at_the_swap_deadline_gets_a_retryable_503() {
    let mut site = Site::harness(2, 30).await;
    std::fs::write(site.harness_home().join("mock-mode"), "hang").unwrap();
    let (old, addr) = site.start().await;
    let turn = harness_turn(addr);
    site.wait_prompt().await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    let (status, retry, body) = turn.await.unwrap();
    assert_eq!(status, 503, "{body}\n{}", site.log_text());
    assert_eq!(retry.as_deref(), Some("1"));
    assert!(body.contains("pill-router is restarting"), "{body}");
    assert!(
        site.wait_gone(old, Duration::from_secs(20)).await,
        "old process still running\n{}",
        site.log_text()
    );
    let log = site.plain_log();
    assert!(
        log.lines()
            .any(|l| l.contains("drain timeout reached") && l.contains(r#"deadline="swap""#)),
        "{log}"
    );
    // Named with its account while it still ran.
    let named = site.named();
    assert_eq!(named.len(), 1, "{log}");
    for part in ["target=acct:cc-1", r#"transport="harness""#] {
        assert!(named[0].contains(part), "no {part}: {}", named[0]);
    }
    // One local row naming no account, read through the new process.
    let addr = site.wait_serving(|p| p == new).await;
    let errors: Value = reqwest::get(format!("http://{addr}/api/errors"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = errors["errors"].as_array().cloned().unwrap_or_default();
    let cut: Vec<_> = rows
        .iter()
        .filter(|e| e["kind"] == "shutdown_cut")
        .collect();
    assert_eq!(cut.len(), 1, "{errors}");
    assert!(cut[0]["target"].is_null(), "{errors}");
    assert!(
        rows.iter().all(|e| e["kind"] != "mid_stream_error"),
        "{errors}"
    );
}

/// A stop reaching the old process during a long swap drain (systemd stops
/// the whole unit) cuts what is left of it to the stop drain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_a_long_swap_drain_ends_it_within_the_stop_drain() {
    let mut site = Site::harness(60, 2).await;
    std::fs::write(site.harness_home().join("mock-mode"), "hang").unwrap();
    let (old, addr) = site.start().await;
    let turn = harness_turn(addr);
    site.wait_prompt().await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    assert!(
        alive(old),
        "the old process is not draining\n{}",
        site.log_text()
    );
    let stopped = Instant::now();
    kill(old, "-TERM");
    // 2 s stop drain, 1 s close grace, the harness stop and at most the
    // rest of the stop budget for the cut answer: never the 60 s.
    assert!(
        site.wait_gone(old, Duration::from_secs(15)).await,
        "the old process still runs\n{}",
        site.log_text()
    );
    let took = stopped.elapsed();
    assert!(took < Duration::from_secs(10), "{took:?}");
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert!(status.success(), "old exited {status}\n{}", site.log_text());
    let (code, retry, body) = turn.await.unwrap();
    assert_eq!(code, 503, "{body}\n{}", site.log_text());
    assert_eq!(retry.as_deref(), Some("1"));
    let log = site.plain_log();
    let drained = log
        .lines()
        .find(|l| l.contains("upgrade: old drained"))
        .unwrap_or_else(|| panic!("no old drained line\n{log}"));
    assert!(drained.contains(r#"deadline="stop""#), "{drained}");
    eprintln!("stop mid swap drain: old gone {took:?} after TERM");
}

/// A service stop signals the router and its harnesses together, and the
/// harness may die first. Its turn is the router's shutdown all the same: a
/// retryable 503 for the unsent non-streaming reply, no upstream row, no
/// failover, no second harness.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_that_kills_the_harness_first_is_still_a_shutdown_cut() {
    let mut site = Site::harness(120, 30).await;
    std::fs::write(site.harness_home().join("mock-mode"), "hang").unwrap();
    let (router, addr) = site.start().await;
    let turn = harness_turn(addr);
    site.wait_prompt().await;
    let harness: u32 = std::fs::read_to_string(site.dir.path().join("harness.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // What a unit stop does to the whole cgroup, harness first.
    kill(harness, "-TERM");
    kill(router, "-TERM");
    let (status, retry, body) = turn.await.unwrap();
    assert_eq!(status, 503, "{body}\n{}", site.log_text());
    assert_eq!(retry.as_deref(), Some("1"));
    assert!(body.contains("pill-router is restarting"), "{body}");
    assert!(
        site.wait_gone(router, Duration::from_secs(40)).await,
        "the router still runs\n{}",
        site.log_text()
    );
    let log = site.plain_log();
    assert!(!log.contains("failing over"), "{log}");
    // One harness only: nothing was started after the stop.
    let methods =
        std::fs::read_to_string(site.harness_home().join("mock-methods.log")).unwrap_or_default();
    assert_eq!(
        methods.lines().filter(|l| *l == "initialize").count(),
        1,
        "{methods}"
    );
    // The error log, read through a router started again.
    let mut again = site.spawn();
    let again_pid = again.id();
    let addr = site.wait_serving(|p| p == again_pid).await;
    let errors: Value = reqwest::get(format!("http://{addr}/api/errors"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = errors["errors"].as_array().cloned().unwrap_or_default();
    assert!(
        rows.iter().all(|e| e["provenance"] != "upstream"),
        "{errors}"
    );
    let cut: Vec<_> = rows
        .iter()
        .filter(|e| e["kind"] == "shutdown_cut")
        .collect();
    assert_eq!(cut.len(), 1, "{errors}");
    assert!(cut[0]["target"].is_null(), "{errors}");
    let _ = again.kill();
    let _ = again.wait();
}

/// In the prompt, the session key, the API key and the User-Agent past its
/// product token: never in a log line or an error row.
const SECRET: &str = "marker-sentinel";

/// One request for `model` from a client that calls itself `product`:
/// `(status, body)`, or `None` when the connection was cut.
fn call(
    addr: SocketAddr,
    model: &'static str,
    product: &'static str,
) -> tokio::task::JoinHandle<Option<(u16, String)>> {
    tokio::spawn(async move {
        let r = reqwest::Client::new()
            .post(format!("http://{addr}/v1/chat/completions"))
            .timeout(Duration::from_secs(120))
            .header("user-agent", format!("{product} ({SECRET}; arm64)"))
            .header("authorization", format!("Bearer {SECRET}"))
            .header("x-session-id", SECRET)
            .json(&json!({"model": model, "stream": model == "gpt-hang",
                          "messages": [{"role": "user", "content": SECRET}]}))
            .send()
            .await
            .ok()?;
        let status = r.status().as_u16();
        Some((status, r.text().await.ok()?))
    })
}

impl Site {
    /// Wait until the upstream has got `n` requests it holds.
    async fn wait_held(&self, n: usize) {
        self.wait_for("the upstream to hold the requests", || {
            self.held.load(Ordering::SeqCst) >= n
        })
        .await;
    }

    async fn wait_logged(&self, line: &str) {
        self.wait_for(line, || self.plain_log().contains(line))
            .await;
    }

    async fn wait_for(&self, what: &str, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < until, "no {what}\n{}", self.log_text());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// When the router wrote the first log line with `what`.
    fn logged_at(&self, what: &str) -> chrono::DateTime<chrono::Utc> {
        let log = self.plain_log();
        let line = log.lines().find(|l| l.contains(what));
        let line = line.unwrap_or_else(|| panic!("no {what}\n{log}"));
        let at = line.split_whitespace().next().unwrap();
        at.parse().unwrap_or_else(|e| panic!("{e}: {line}"))
    }

    /// The log lines naming a request still running at the end of a drain.
    fn named(&self) -> Vec<String> {
        let log = self.plain_log();
        log.lines()
            .filter(|l| l.contains("request still running at the end of the drain"))
            .map(str::to_string)
            .collect()
    }

    /// The `shutdown_cut` rows, read through the router at `addr`.
    async fn cut_rows(&self, addr: SocketAddr) -> Vec<Value> {
        let errors: Value = reqwest::get(format!("http://{addr}/api/errors"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!errors.to_string().contains(SECRET), "{errors}");
        let mut rows = errors["errors"].as_array().cloned().unwrap();
        rows.retain(|e| e["kind"] == "shutdown_cut");
        rows
    }

    /// Start a streaming and a non-streaming request the upstream never
    /// ends.
    async fn hang_two(&self, addr: SocketAddr) {
        call(addr, "gpt-hang", "stream-app/1.0");
        call(addr, "gpt-hang-json", "json-app/2.0");
        self.wait_held(2).await;
    }

    /// [`Site::hang_two`]'s requests were each named once in the log and
    /// recorded once, blaming no target, after at least `age` seconds.
    async fn assert_two_cut(&self, addr: SocketAddr, age: u64) {
        let log = self.plain_log();
        assert!(!log.contains(SECRET), "{log}");
        let named = self.named();
        assert_eq!(named.len(), 2, "{log}");
        let rows = self.cut_rows(addr).await;
        assert_eq!(rows.len(), 2, "{rows:?}\n{log}");
        for (model, product) in [
            ("gpt-hang", "stream-app/1.0"),
            ("gpt-hang-json", "json-app/2.0"),
        ] {
            let line = named
                .iter()
                .find(|l| l.contains(&format!("model={model} ")))
                .unwrap_or_else(|| panic!("{model} is not named: {named:?}"));
            for part in [
                r#"route="/v1/chat/completions""#,
                &format!("client_product=\"{product}\""),
                "target=api:mock",
                r#"transport="http""#,
            ] {
                assert!(line.contains(part), "no {part}: {line}");
            }
            let row = rows
                .iter()
                .find(|r| r["model"] == model)
                .unwrap_or_else(|| panic!("{model} has no row: {rows:?}"));
            assert_eq!(row["provenance"], "local", "{row}");
            assert!(row["target"].is_null() && row["status"].is_null(), "{row}");
            assert!(!row.to_string().contains(product), "{row}");
            let secs: u64 = row["message"]
                .as_str()
                .and_then(|m| {
                    m.strip_prefix(
                        "still running when pill-router upgraded or restarted; cut off after ",
                    )
                })
                .and_then(|m| m.strip_suffix(" s"))
                .and_then(|m| m.parse().ok())
                .unwrap_or_else(|| panic!("{row}"));
            assert!(secs >= age, "{row}");
        }
    }
}

/// A direct HTTP upstream is never stopped, so a request on it still runs as
/// the old process exits: it is named in the log and gets its row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_running_at_the_swap_deadline_are_named_and_recorded() {
    let mut site = Site::drains(2, 30).await;
    let (old, addr) = site.start().await;
    site.hang_two(addr).await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    assert!(
        site.wait_gone(old, Duration::from_secs(20)).await,
        "old process still running\n{}",
        site.log_text()
    );
    let log = site.plain_log();
    assert!(
        log.lines().any(|l| l.contains("drain timeout reached")
            && l.contains("in_flight=2")
            && l.contains("connections=2")
            && l.contains(r#"deadline="swap""#)),
        "{log}"
    );
    let addr = site.wait_serving(|p| p == new).await;
    site.assert_two_cut(addr, 2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_running_at_the_stop_deadline_are_named_and_recorded() {
    let mut site = Site::drains(60, 2).await;
    let (router, addr) = site.start().await;
    site.hang_two(addr).await;
    kill(router, "-TERM");
    assert!(
        site.wait_gone(router, Duration::from_secs(20)).await,
        "the router still runs\n{}",
        site.log_text()
    );
    let mut again = site.spawn();
    let pid = again.id();
    let addr = site.wait_serving(|p| p == pid).await;
    site.assert_two_cut(addr, 2).await;
    let _ = again.kill();
    let _ = again.wait();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_running_as_the_new_process_dies_are_named_and_recorded() {
    let mut site = Site::drains(60, 30).await;
    let (old, addr) = site.start().await;
    site.hang_two(addr).await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    kill(site.pid().unwrap(), "-KILL");
    assert!(
        site.wait_gone(old, Duration::from_secs(20)).await,
        "the old process still runs\n{}",
        site.log_text()
    );
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert!(!status.success(), "old exited {status}");
    let mut again = site.spawn();
    let pid = again.id();
    let addr = site.wait_serving(|p| p == pid).await;
    site.assert_two_cut(addr, 0).await;
    let _ = again.kill();
    let _ = again.wait();
}

/// How many swaps a test may take whose point a stalled machine can miss.
const TRIES: usize = 4;

/// One request ends inside the drain, one after its deadline while the cut
/// answers go out: both are answered in full, and neither gets a row.
///
/// The router gives the late one a second. A machine that stalls meanwhile
/// takes it away, and that swap shows nothing: the next one may.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_ends_before_the_exit_gets_no_row() {
    for n in 1..=TRIES {
        if a_late_request_is_answered().await {
            return;
        }
        eprintln!("swap {n}: no answer to the late request in its second");
    }
    panic!("no late request was answered in {TRIES} swaps");
}

/// `false` when the late request had the whole second it is due and missed it.
async fn a_late_request_is_answered() -> bool {
    let mut site = Site::drains(5, 30).await;
    let (old, addr) = site.start().await;
    let early = call(addr, "gpt-gate-early", "app/1");
    site.wait_held(1).await;
    let late = call(addr, "gpt-gate-late", "app/1");
    site.wait_held(2).await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    site.gate.add_permits(1);
    let (status, body) = early.await.unwrap().expect("a whole answer");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("let through"), "{body}");
    site.wait_logged("drain timeout reached").await;
    site.gate.add_permits(1);
    let late = late.await.unwrap();
    assert!(
        site.wait_gone(old, Duration::from_secs(20)).await,
        "old process still running\n{}",
        site.log_text()
    );
    // Its second was over first: it was cut, or answered on the way out, when
    // the row was already made.
    let over = if site.plain_log().contains("the requests the exit cuts") {
        Some("the requests the exit cuts")
    } else {
        late.is_none().then_some("upgrade: old drained")
    };
    if let Some(over) = over {
        let given = site.logged_at(over) - site.logged_at("drain timeout reached");
        assert!(
            given >= chrono::Duration::seconds(1),
            "given up on after only {given}\n{}",
            site.log_text()
        );
        return false;
    }
    let (status, body) = late.expect("a whole answer");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("let through"), "{body}");
    // Only the late one was still running at the deadline.
    let named = site.named();
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].contains("model=gpt-gate-late "), "{}", named[0]);
    let addr = site.wait_serving(|p| p == new).await;
    let rows = site.cut_rows(addr).await;
    assert!(rows.is_empty(), "{rows:?}");
    true
}

/// Another writer holds the database as the old process exits: the rows of
/// the requests it cuts, and what those cost, are given up and the process is
/// gone in time, not after the 5 s each write usually waits.
///
/// A stalled machine only ever makes an exit look longer, so one in time is
/// enough: an exit that waits for the database takes its 5 s in every swap.
async fn a_locked_database_never_holds_up(end: SwapEnd) {
    // 1 s for the cut answers, 1 s for their error rows, 1 s for what they
    // cost, and some room.
    const LIMIT: Duration = Duration::from_secs(4);
    let mut slow = Vec::new();
    while slow.len() < TRIES {
        let (took, log) = an_exit_with_the_database_locked(end).await;
        if took < LIMIT {
            return;
        }
        eprintln!("an exit that took {took:?}:\n{log}");
        slow.push(took);
    }
    panic!("no exit within {LIMIT:?}: {slow:?}");
}

/// Why the old process of a swap exits with requests still running.
#[derive(Clone, Copy, PartialEq)]
enum SwapEnd {
    /// Its drain is over.
    Drained,
    /// The new process died.
    NewDied,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_locked_database_never_holds_up_the_exit() {
    a_locked_database_never_holds_up(SwapEnd::Drained).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_locked_database_never_holds_up_the_exit_after_the_new_process_died() {
    a_locked_database_never_holds_up(SwapEnd::NewDied).await;
}

/// How long the old process took from the end of its drain to its own, and
/// the log.
async fn an_exit_with_the_database_locked(end: SwapEnd) -> (Duration, String) {
    let drain = if end == SwapEnd::Drained { 3 } else { 60 };
    let mut site = Site::paid(drain, 30).await;
    let (old, addr) = site.start().await;
    let _hung = site.hang_two_paid(addr).await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    let db = site.other_writer();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    match end {
        SwapEnd::Drained => site.wait_logged("drain timeout reached").await,
        SwapEnd::NewDied => kill(new, "-KILL"),
    }
    let began = Instant::now();
    assert!(
        site.wait_gone(old, Duration::from_secs(40)).await,
        "old process still running\n{}",
        site.log_text()
    );
    let took = began.elapsed();
    db.execute_batch("ROLLBACK").unwrap();
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert_eq!(
        status.success(),
        end == SwapEnd::Drained,
        "old exited {status}"
    );
    let log = site.plain_log();
    assert!(log.contains("record the requests the exit cuts"), "{log}");
    assert!(
        !log.contains("recorded the requests the exit cuts"),
        "{log}"
    );
    assert_eq!(site.named().len(), 2, "{log}");
    let count = |sql: &str| -> f64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    let cut = "SELECT CAST(COUNT(*) AS REAL) FROM error_events WHERE kind = 'shutdown_cut'";
    assert_eq!(count(cut), 0.0, "{log}");
    (took, log)
}

/// A swap with no stop, whose drain ends with two paid requests running: the
/// database is free, so what each cost is recorded, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_a_request_cut_by_a_swap_cost_is_recorded() {
    let mut site = Site::paid(2, 30).await;
    let (old, addr) = site.start().await;
    let _hung = site.hang_two_paid(addr).await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    assert!(
        site.wait_gone(old, Duration::from_secs(20)).await,
        "old process still running\n{}",
        site.log_text()
    );
    let log = site.plain_log();
    assert!(log.contains(r#"deadline="swap""#), "{log}");
    let db = site.other_writer();
    let count = |sql: &str| -> f64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    // The stream reported 2,000 tokens; the waiting request is charged its
    // own size as input. $1,000 per million tokens.
    let waiting = asked("gpt-gate-paid", false).to_string().len() / 4;
    let want = (2000 + waiting) as f64 / 1000.0;
    let spent = count("SELECT TOTAL(spent_usd) FROM api_keys");
    assert!((spent - want).abs() < 1e-6, "{spent}, not {want}\n{log}");
    let billed = count("SELECT TOTAL(actual_api_usd) FROM usage_rollups");
    assert!((billed - want).abs() < 1e-6, "{billed}, not {want}\n{log}");
    let requests = "SELECT CAST(TOTAL(requests) AS REAL) FROM usage_rollups";
    assert_eq!(count(requests), 2.0, "{log}");
}

/// A stop's whole budget past its drain (`TERM_FLUSH_SLACK`), and room for a
/// loaded machine to see the process gone.
const STOP_SLACK: Duration = Duration::from_millis(3000 + 1500);

/// `(status, body)` of a request the stop leaves unanswered or cuts, and when
/// it came: `None` when the connection was cut.
type Answer = tokio::task::JoinHandle<Option<(u16, String, Instant)>>;

impl Site {
    /// [`Site::harness`] that asks for API keys, with `gpt-hang-paid` and
    /// `gpt-gate-paid` on a priced provider.
    async fn paid(swap_drain_secs: u64, drain_secs: u64) -> Site {
        let site = Site::harness(swap_drain_secs, drain_secs).await;
        let text = std::fs::read_to_string(&site.config).unwrap();
        let upstream = text
            .lines()
            .find_map(|l| l.strip_prefix("base_url = "))
            .unwrap()
            .to_string();
        let text = format!(
            r#"{text}
[auth]
api = "api_keys"

[[api_providers]]
id = "paid"
dialect = "openai_chat"
base_url = {upstream}
api_keys = ["sk-mock-paid-0123456789"]
[api_providers.pricing]
input_per_mtok = 1000.0
output_per_mtok = 1000.0

[[models]]
model = "gpt-hang-paid"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["paid"] }}

[[models]]
model = "gpt-gate-paid"
[[models.tiers]]
target = {{ kind = "api_provider_pool", providers = ["paid"] }}
"#
        );
        std::fs::write(&site.config, text).unwrap();
        std::fs::write(site.harness_home().join("mock-mode"), "hang").unwrap();
        site
    }

    /// A new API key's secret.
    async fn api_key(&self, addr: SocketAddr) -> String {
        let made: Value = reqwest::Client::new()
            .post(format!("http://{addr}/api/auth/keys"))
            .json(&json!({"name": "test"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        made["secret_once"]
            .as_str()
            .unwrap_or_else(|| panic!("{made}"))
            .to_string()
    }

    /// Start `streams` streams that never end, every other one on the priced
    /// provider, each in a session of its own, and one harness turn; wait
    /// until all of them run.
    async fn hang_streams(&self, addr: SocketAddr, streams: usize) -> (Vec<Answer>, Answer) {
        let key = self.api_key(addr).await;
        let hung = (0..streams)
            .map(|n| {
                let model = ["gpt-hang", "gpt-hang-paid"][n % 2];
                ask(addr, &key, model, true, format!("s{n}"))
            })
            .collect();
        self.wait_held(streams).await;
        let turn = ask(addr, &key, "claude-opus-5-5", false, "turn".into());
        self.wait_prompt().await;
        (hung, turn)
    }

    /// A stream and a request still waiting for its answer, both on the
    /// priced provider: each leaves a usage row and what it cost.
    async fn hang_two_paid(&self, addr: SocketAddr) -> [Answer; 2] {
        let key = self.api_key(addr).await;
        let hung = [("gpt-hang-paid", true), ("gpt-gate-paid", false)]
            .map(|(model, stream)| ask(addr, &key, model, stream, model.into()));
        self.wait_held(2).await;
        hung
    }

    /// Another process's connection to the router's database.
    fn other_writer(&self) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(self.data.join("private").join("pill-router.db"));
        let db = db.unwrap();
        db.busy_timeout(Duration::from_secs(20)).unwrap();
        db
    }
}

/// The body of a request for `model`.
fn asked(model: &str, stream: bool) -> Value {
    json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "hi"}]})
}

/// One request with an API key and a session of its own.
fn ask(addr: SocketAddr, key: &str, model: &'static str, stream: bool, session: String) -> Answer {
    let key = key.to_string();
    tokio::spawn(async move {
        let r = reqwest::Client::new()
            .post(format!("http://{addr}/v1/chat/completions"))
            .timeout(Duration::from_secs(120))
            .bearer_auth(key)
            .header("x-session-id", session)
            .json(&asked(model, stream))
            .send()
            .await
            .ok()?;
        let status = r.status().as_u16();
        let body = r.text().await.ok()?;
        Some((status, body, Instant::now()))
    })
}

/// The cut turn's client got its retryable answer, and each cut stream's
/// connection closed. When the turn's answer came.
async fn assert_answered(site: &Site, hung: Vec<Answer>, turn: Answer) -> Instant {
    let (status, body, at) = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the turn's connection is closed")
        .unwrap()
        .unwrap_or_else(|| panic!("the turn got no answer\n{}", site.log_text()));
    assert_eq!(status, 503, "{body}\n{}", site.log_text());
    assert!(body.contains("pill-router is restarting"), "{body}");
    for h in hung {
        let cut = tokio::time::timeout(Duration::from_secs(5), h).await;
        assert!(cut.expect("the stream's connection is closed").is_ok());
    }
    at
}

/// The answer to what a stop cut goes out as soon as the harness stops, at
/// the drain limit and its 1 s close grace: no database write goes first,
/// which with the database locked takes the 2 s left of the budget.
fn assert_answered_first(stopped: Instant, answered: Instant, drain: u64) {
    let took = answered - stopped;
    let limit = Duration::from_secs(drain + 1) + Duration::from_millis(1500);
    assert!(took < limit, "answered only {took:?} after the stop");
}

/// Another process holds the database through a whole stop: neither the
/// binding flush, nor the background work, nor the cut requests' usage rows
/// and key spend take the stop past its budget, and the cut turn is still
/// answered.
async fn a_stop_with_the_database_locked(streams: usize) {
    const DRAIN: u64 = 2;
    let mut site = Site::paid(60, DRAIN).await;
    let (router, addr) = site.start().await;
    let (hung, turn) = site.hang_streams(addr, streams).await;
    let db = site.other_writer();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let stopped = Instant::now();
    kill(router, "-TERM");
    let gone = site.wait_gone(router, Duration::from_secs(90)).await;
    let took = stopped.elapsed();
    db.execute_batch("ROLLBACK").unwrap();
    eprintln!("exit with the database locked: stop, {streams} streams: {took:?} after TERM");
    assert!(gone, "the router still runs\n{}", site.log_text());
    assert!(
        took < Duration::from_secs(DRAIN) + STOP_SLACK,
        "{took:?}\n{}",
        site.log_text()
    );
    let answered = assert_answered(&site, hung, turn).await;
    assert_answered_first(stopped, answered, DRAIN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_with_the_database_locked_and_one_stream_ends_in_its_budget() {
    a_stop_with_the_database_locked(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_with_the_database_locked_and_four_streams_ends_in_its_budget() {
    a_stop_with_the_database_locked(4).await;
}

/// The same for a stop that reaches the old process during a swap drain.
async fn a_stop_mid_swap_with_the_database_locked(streams: usize) {
    const DRAIN: u64 = 2;
    let mut site = Site::paid(60, DRAIN).await;
    let (old, addr) = site.start().await;
    let (hung, turn) = site.hang_streams(addr, streams).await;
    let out = site.upgrade(&[]).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    assert!(alive(old), "not draining\n{}", site.log_text());
    let db = site.other_writer();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let stopped = Instant::now();
    kill(old, "-TERM");
    let gone = site.wait_gone(old, Duration::from_secs(90)).await;
    let took = stopped.elapsed();
    db.execute_batch("ROLLBACK").unwrap();
    eprintln!(
        "exit with the database locked: stop mid-swap, {streams} streams: {took:?} after TERM"
    );
    assert!(gone, "the old process still runs\n{}", site.log_text());
    assert!(
        took < Duration::from_secs(DRAIN) + STOP_SLACK,
        "{took:?}\n{}",
        site.log_text()
    );
    let status = site.first.as_mut().unwrap().wait().unwrap();
    assert!(status.success(), "old exited {status}");
    let answered = assert_answered(&site, hung, turn).await;
    assert_answered_first(stopped, answered, DRAIN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_mid_swap_with_the_database_locked_and_one_stream_ends_in_its_budget() {
    a_stop_mid_swap_with_the_database_locked(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_mid_swap_with_the_database_locked_and_four_streams_ends_in_its_budget() {
    a_stop_mid_swap_with_the_database_locked(4).await;
}

/// The other writer lets go while the stop is past its drain: nothing the
/// cut requests leave behind is lost.
async fn a_stop_keeps_every_row(mid_swap: bool) {
    let mut site = Site::paid(60, 2).await;
    let (router, addr) = site.start().await;
    let (hung, turn) = site.hang_streams(addr, 4).await;
    if mid_swap {
        let out = site.upgrade(&[]).await;
        assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    }
    let db = site.other_writer();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    kill(router, "-TERM");
    // Logged at the drain limit and its close grace of 1 s.
    site.wait_logged("drain timeout reached").await;
    db.execute_batch("ROLLBACK").unwrap();
    assert!(
        site.wait_gone(router, Duration::from_secs(60)).await,
        "the router still runs\n{}",
        site.log_text()
    );
    assert_answered(&site, hung, turn).await;
    let count = |sql: &str| -> f64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    let log = site.plain_log();
    let usage = |model: &str| {
        count(&format!(
            "SELECT CAST(TOTAL(requests) AS REAL) FROM usage_rollups WHERE model = '{model}'"
        ))
    };
    assert_eq!(usage("gpt-hang"), 2.0, "{log}");
    assert_eq!(usage("gpt-hang-paid"), 2.0, "{log}");
    // Two streams of 2,000 tokens at $1,000 per million.
    let spent = count("SELECT TOTAL(spent_usd) FROM api_keys");
    assert!((spent - 4.0).abs() < 1e-6, "{spent}\n{log}");
    // The four streams' sessions, whatever the cut turn's kept.
    let bound = "SELECT CAST(COUNT(*) AS REAL) FROM session_affinity WHERE model LIKE 'gpt-hang%'";
    assert_eq!(count(bound), 4.0, "{log}");
    let cut = "SELECT CAST(COUNT(*) AS REAL) FROM error_events WHERE kind = 'shutdown_cut'";
    assert_eq!(count(cut), 5.0, "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_keeps_every_row_once_the_database_is_free_again() {
    a_stop_keeps_every_row(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_mid_swap_keeps_every_row_once_the_database_is_free_again() {
    a_stop_keeps_every_row(true).await;
}

/// Which router process a stop reaches, and what else goes on, in
/// [`a_kill_during_a_stops_drain`].
#[derive(Clone, Copy, PartialEq)]
enum Killed {
    /// Another process holds the database for the stop's first second.
    Locked,
    Free,
    /// [`Killed::Locked`], in the old process of a hot swap.
    LockedMidSwap,
}

/// A request finishes as a stop drains and another stream runs on; well
/// before the drain is over the process is killed (`docker stop` does so
/// after 10 s). What the request left is in the database.
async fn a_kill_during_a_stops_drain(case: Killed) {
    let mut site = Site::paid(60, 30).await;
    let (router, addr) = site.start().await;
    let key = site.api_key(addr).await;
    let _hung = ask(addr, &key, "gpt-hang", true, "s0".into());
    // Its session is bound as the upstream answers: only during the stop.
    let paid = ask(addr, &key, "gpt-gate-paid", false, "s1".into());
    site.wait_held(2).await;
    if case == Killed::LockedMidSwap {
        let out = site.upgrade(&[]).await;
        assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    }
    let db = site.other_writer();
    if case != Killed::Free {
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
    }
    let stopped = Instant::now();
    kill(router, "-TERM");
    // The router has seen it, and made its first try, by then.
    tokio::time::sleep(Duration::from_millis(400)).await;
    site.gate.add_permits(1);
    let (status, body, _) = tokio::time::timeout(Duration::from_secs(5), paid)
        .await
        .expect("no answer waits for the database")
        .unwrap()
        .unwrap_or_else(|| panic!("cut\n{}", site.log_text()));
    assert_eq!(status, 200, "{body}\n{}", site.log_text());
    if case != Killed::Free {
        tokio::time::sleep(Duration::from_secs(1).saturating_sub(stopped.elapsed())).await;
        db.execute_batch("ROLLBACK").unwrap();
    }
    tokio::time::sleep(Duration::from_secs(4).saturating_sub(stopped.elapsed())).await;
    assert!(alive(router), "it was not draining\n{}", site.log_text());
    kill(router, "-KILL");
    assert!(site.wait_gone(router, Duration::from_secs(10)).await);

    let log = site.plain_log();
    let count = |sql: &str| -> f64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    let usage = "SELECT CAST(TOTAL(requests) AS REAL) FROM usage_rollups";
    assert_eq!(count(usage), 1.0, "{log}");
    // 2,000 tokens at $1,000 per million.
    let spent = count("SELECT TOTAL(spent_usd) FROM api_keys");
    assert!((spent - 2.0).abs() < 1e-6, "{spent}\n{log}");
    let bound = "SELECT CAST(COUNT(*) AS REAL) FROM session_affinity WHERE model = 'gpt-gate-paid'";
    // The old process of a swap no longer owns the bindings.
    let ours = if case == Killed::LockedMidSwap {
        0.0
    } else {
        1.0
    };
    assert_eq!(count(bound), ours, "{log}");
    // A try that finds the database in use is no news.
    let warned = |l: &&str| l.contains(" WARN ") && l.contains("database is locked");
    assert_eq!(log.lines().find(warned), None, "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_during_a_stops_drain_loses_nothing_the_lock_held_back() {
    a_kill_during_a_stops_drain(Killed::Locked).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_during_a_stops_drain_keeps_the_latest_bindings() {
    a_kill_during_a_stops_drain(Killed::Free).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_during_a_stop_mid_swap_keeps_the_rows_and_leaves_the_bindings() {
    a_kill_during_a_stops_drain(Killed::LockedMidSwap).await;
}

/// A catalogue pass the upstream never answers is still going when the stop
/// arrives: it gets its grace beside the drain, not on top of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_background_pass_adds_nothing_after_the_drain() {
    const DRAIN: u64 = 5;
    let mut site = Site::drains(60, DRAIN).await;
    let text = std::fs::read_to_string(&site.config).unwrap();
    let text = text
        .replace("[pollers]\nenabled = false", "[pollers]\nenabled = true")
        .replace(
            "api_keys = [\"sk-mock-upgrade-0123456789\"]\n",
            "api_keys = [\"sk-mock-upgrade-0123456789\"]\n[api_providers.discovery]\nenabled = true\n",
        );
    std::fs::write(&site.config, text).unwrap();
    let (router, addr) = site.start().await;
    // The pass's listing.
    site.wait_held(1).await;
    call(addr, "gpt-hang", "app/1");
    site.wait_held(2).await;
    let stopped = Instant::now();
    kill(router, "-TERM");
    assert!(
        site.wait_gone(router, Duration::from_secs(60)).await,
        "the router still runs\n{}",
        site.log_text()
    );
    let took = stopped.elapsed();
    eprintln!("stop with a background pass going: {took:?} after TERM");
    assert!(
        took < Duration::from_secs(DRAIN) + STOP_SLACK,
        "{took:?}\n{}",
        site.log_text()
    );
}

/// A client's next request on a connection it kept can still reach the old
/// process just before the swap drain's limit: it gets the limit from its
/// own start, while the one older than the swap is cut with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_that_starts_late_in_a_swap_drain_finishes() {
    const LIMIT: Duration = Duration::from_secs(6);
    let mut site = Site::drains(LIMIT.as_secs(), 30).await;
    let (old, addr) = site.start().await;
    // One connection, kept alive.
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(1)
        .build()
        .unwrap();
    let health = format!("http://{addr}/healthz");
    let first = client.get(&health).send().await.unwrap();
    assert!(first.status().is_success());
    first.bytes().await.unwrap();
    // Older than the swap, and never ending: it earns no time.
    call(addr, "gpt-hang", "app/1");
    site.wait_held(1).await;
    let out = site.upgrade(&[]).await;
    let swapped = Instant::now();
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let new = site.pid().unwrap();
    assert_ne!(new, old);

    tokio::time::sleep(LIMIT.saturating_sub(Duration::from_millis(2500))).await;
    // ~5 s of stream from here: past the limit.
    let body = chat(&client, addr, "gpt-slow")
        .await
        .unwrap_or_else(|e| panic!("{e}\n{}", site.log_text()));
    let ended = swapped.elapsed();
    assert!(body.contains("[DONE]"), "{body}\n{}", site.log_text());
    assert!(ended > LIMIT, "it ended too early to prove anything");
    // The old process served it, and leaves once it is done: 1 s of close
    // grace, 1 s for the cut answers, the rows.
    assert!(
        site.wait_gone(old, Duration::from_secs(5)).await,
        "old process still running\n{}",
        site.log_text()
    );
    let log = site.plain_log();
    let waits = log
        .lines()
        .find(|l| l.contains("started during the swap drain"))
        .unwrap_or_else(|| panic!("the drain was never extended\n{log}"));
    assert!(waits.contains("requests=1"), "{waits}");
    let end = log.find("drain timeout reached").expect("the real end");
    assert!(
        log.find("started during the swap drain").unwrap() < end,
        "{log}"
    );
    let named = site.named();
    assert_eq!(named.len(), 1, "{named:?}");
    assert!(named[0].contains("model=gpt-hang "), "{}", named[0]);
}

/// A connection kept alive on the process that accepted it: across a hot swap
/// it brings the old process one more request.
struct Kept(tokio::net::TcpStream);

/// What a [`Kept`] connection got last: its status, head and body.
struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Kept {
    async fn open(addr: SocketAddr) -> Kept {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut io = tokio::net::TcpStream::connect(addr).await.unwrap();
        io.write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        // The whole answer is one JSON object.
        while !got.ends_with(b"}}") {
            let n = tokio::time::timeout(Duration::from_secs(30), io.read(&mut buf))
                .await
                .expect("no answer")
                .unwrap();
            assert!(n > 0, "closed after {:?}", String::from_utf8_lossy(&got));
            got.extend_from_slice(&buf[..n]);
        }
        Kept(io)
    }

    async fn many(addr: SocketAddr, n: usize) -> Vec<Kept> {
        let mut all = Vec::new();
        for _ in 0..n {
            all.push(Kept::open(addr).await);
        }
        all
    }

    /// The last request on this connection: the answer closes it.
    async fn ask(self, method: &str, path: &str, body: &str) -> Reply {
        self.send(method, path, "", body).await
    }

    /// [`Kept::ask`] before the swap commits: until then the old process
    /// closes a connection only when told to.
    async fn ask_and_close(self, method: &str, path: &str) -> Reply {
        self.send(method, path, "Connection: close\r\n", "").await
    }

    async fn send(mut self, method: &str, path: &str, header: &str, body: &str) -> Reply {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{header}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        self.0.write_all(request.as_bytes()).await.unwrap();
        let mut got = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), self.0.read_to_end(&mut got))
            .await
            .expect("the answer did not close its connection")
            .unwrap();
        let got = String::from_utf8_lossy(&got).to_string();
        let (head, body) = got.split_once("\r\n\r\n").expect("an HTTP answer");
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            body: body.to_string(),
        }
    }
}

impl Site {
    /// Change `[auth]` settings through the router that accepts at `addr`.
    async fn put_auth(&self, addr: SocketAddr, body: Value) {
        let r = reqwest::Client::new()
            .put(format!("http://{addr}/api/auth/settings"))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status();
        assert!(status.is_success(), "{status}\n{}", self.log_text());
    }

    /// Hot-swap `old` for a new process.
    async fn swap(&self, old: u32) {
        let out = self.upgrade(&[]).await;
        assert!(out.status.success(), "{}\n{}", text(&out), self.log_text());
        assert_ne!(self.pid(), Some(old));
        assert!(alive(old), "nothing drains\n{}", self.log_text());
    }
}

/// Password sign-in turned on through the new process holds at once on every
/// connection the old one still has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_process_asks_for_a_sign_in_turned_on_after_the_swap() {
    let mut site = Site::drains(60, 30).await;
    let (old, addr) = site.start().await;
    let kept = Kept::open(addr).await;
    let running = call(addr, "gpt-gate-early", "app/1");
    site.wait_held(1).await;
    site.swap(old).await;
    let settings = json!({"password": "correct horse battery", "portal": "password"});
    site.put_auth(addr, settings).await;

    let r = kept.ask("GET", "/api/auth/settings", "").await;
    assert_eq!(r.status, 401, "{}\n{}", r.body, site.log_text());
    assert!(alive(old), "it was the old process that answered");
    site.gate.add_permits(1);
    let (status, body) = running.await.unwrap().expect("the running request was cut");
    assert_eq!(status, 200, "{body}");
}

/// A change made on the old process after the swap undoes nothing the new one
/// saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_process_never_writes_an_old_config_back() {
    let mut site = Site::drains(60, 30).await;
    let (old, addr) = site.start().await;
    let kept = Kept::open(addr).await;
    call(addr, "gpt-hang", "app/1");
    site.wait_held(1).await;
    site.swap(old).await;
    site.put_auth(addr, json!({"mcp": "bearer_tokens"})).await;

    let change = r#"{"mcp_accept_api_keys": true}"#;
    let r = kept.ask("PUT", "/api/auth/settings", change).await;
    assert_eq!(r.status, 200, "{}\n{}", r.body, site.log_text());
    let file = std::fs::read_to_string(&site.config).unwrap();
    assert!(file.contains("mcp_accept_api_keys = true"), "{file}");
    assert!(file.contains(r#"mcp = "bearer_tokens""#), "{file}");
}

/// The watcher of the old process runs to its end: `/v1`, which looks at no
/// file per request, follows it too, and the running request is not cut.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_process_follows_the_config_while_it_drains() {
    let mut site = Site::drains(60, 30).await;
    let (old, addr) = site.start().await;
    let kept = Kept::open(addr).await;
    let running = call(addr, "gpt-gate-early", "app/1");
    site.wait_held(1).await;
    site.swap(old).await;
    site.put_auth(addr, json!({"api": "api_keys"})).await;
    // The new process saved it itself, so only the old one reloads.
    site.wait_logged("config reloaded").await;
    let r = kept.ask("GET", "/v1/models", "").await;
    assert_eq!(r.status, 401, "{}\n{}", r.body, site.log_text());
    site.gate.add_permits(1);
    let (status, body) = running.await.unwrap().expect("the running request was cut");
    assert_eq!(status, 200, "{body}");
}

/// The new version may save what the old one cannot read: the old process
/// then answers nothing that depends on it, but lets `/v1` clients finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_old_process_refuses_control_requests_under_rules_it_cannot_know() {
    let mut site = Site::drains(60, 30).await;
    let (old, addr) = site.start().await;
    let mut kept = Kept::many(addr, 13).await;
    let mut kept = move || kept.pop().unwrap();
    let running = call(addr, "gpt-gate-early", "app/1");
    site.wait_held(1).await;
    site.swap(old).await;
    let good = std::fs::read_to_string(&site.config).unwrap();
    let chat =
        r#"{"model": "gpt-fast", "stream": true, "messages": [{"role": "user", "content": "hi"}]}"#;
    for auth in [r#"portal = "passkey""#, "passkeys_only = true"] {
        let bad = format!("{good}\n[auth]\n{auth}\n");
        std::fs::write(&site.config, &bad).unwrap();
        for (method, path, body) in [
            ("GET", "/api/auth/status", ""),
            ("PUT", "/api/auth/settings", r#"{"mcp": "bearer_tokens"}"#),
            ("POST", "/mcp", "{}"),
            ("POST", "/acp", "{}"),
        ] {
            let r = kept().ask(method, path, body).await;
            assert_eq!(r.status, 503, "{path}: {}\n{}", r.body, site.log_text());
            assert!(r.head.contains("\r\nretry-after: 1"), "{}", r.head);
            assert!(r.head.contains("\r\nconnection: close"), "{}", r.head);
            assert!(r.body.contains("just updated"), "{}", r.body);
        }
        assert_eq!(std::fs::read_to_string(&site.config).unwrap(), bad);
        let r = kept().ask("GET", "/healthz", "").await;
        assert_eq!(r.status, 200, "{}", r.body);
        let r = kept().ask("POST", "/v1/chat/completions", chat).await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.body.contains("[DONE]"), "{}", r.body);
    }
    // It loads again.
    std::fs::write(&site.config, &good).unwrap();
    let r = kept().ask("GET", "/api/auth/status", "").await;
    assert_eq!(r.status, 200, "{}\n{}", r.body, site.log_text());
    assert!(alive(old), "it was the old process that answered");
    site.gate.add_permits(1);
    let (status, body) = running.await.unwrap().expect("the running request was cut");
    assert_eq!(status, 200, "{body}");
}

impl Site {
    /// A router whose upgrades go on past `released` only once the test lets
    /// them ([`Site::mid_swap`]). A failure prints its log.
    async fn gated() -> Site {
        let mut site = Site::new().await;
        let gate = site.dir.path().join("prepare.gate");
        site.env.push((
            "PILL_ROUTER_TEST_PREPARE_GATE".into(),
            gate.display().to_string(),
        ));
        site.prepare_gate = Some(gate);
        site
    }

    /// The config file with `auth.mcp` set to `mode`.
    fn edit_mcp(&self, mode: &str) {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let text = text.split("\n[auth]\n").next().unwrap();
        let text = format!("{text}\n[auth]\nmcp = \"{mode}\"\n");
        std::fs::write(&self.config, text).unwrap();
    }

    /// Wait until the router at `addr` goes by `auth.mcp = mode`.
    async fn wait_mcp(&self, addr: SocketAddr, mode: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let r = reqwest::get(format!("http://{addr}/api/auth/settings"));
            let settings = r.await.unwrap().text().await.unwrap();
            if settings.contains(&format!(r#""mcp":"{mode}""#)) {
                return;
            }
            assert!(Instant::now() < until, "{settings}\n{}", self.log_text());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Hot-swap a [`Site::gated`] router, and do `then` once the old process
    /// has let go, after the new one read the config. The new one goes on only
    /// when that is done.
    async fn mid_swap(&self, then: impl Future<Output = ()>) -> Output {
        let gate = self.prepare_gate.as_ref().expect("a gated site");
        let meanwhile = async {
            self.wait_logged("upgrade: released").await;
            then.await;
            let log = self.plain_log();
            assert!(!log.contains("child prepared"), "it did not wait");
            std::fs::write(gate, "").unwrap();
        };
        tokio::join!(self.upgrade(&[]), meanwhile).0
    }

    /// The process an upgrade under way started.
    fn new_pid(&self) -> u32 {
        *self.new_pids().last().expect("an upgrade")
    }

    /// The processes the upgrades so far started, oldest first.
    fn new_pids(&self) -> Vec<u32> {
        let log = self.plain_log();
        log.lines()
            .filter(|l| l.contains("upgrade: started the new process"))
            .filter_map(|l| l.split_once("new_pid="))
            .filter_map(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
            .map(|digits| digits.parse().unwrap())
            .collect()
    }

    /// Whether `pid` is a process on this site's config file.
    fn runs(&self, pid: u32) -> bool {
        Command::new("ps")
            .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
            .output()
            .is_ok_and(|o| {
                String::from_utf8_lossy(&o.stdout).contains(&*self.config.to_string_lossy())
            })
    }

    fn reloads(&self) -> usize {
        self.plain_log().matches("config reloaded").count()
    }
}

/// A test that fails in the middle of a swap leaves neither process behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_site_dropped_mid_swap_leaves_no_process() {
    let mut site = Site::gated().await;
    let (old, _) = site.start().await;
    tokio::select! {
        out = site.upgrade(&[]) => panic!("it did not wait: {}", text(&out)),
        _ = site.wait_logged("upgrade: released") => {}
    }
    let new = site.new_pid();
    assert!(alive(old) && alive(new));
    drop(site);
    let until = Instant::now() + Duration::from_secs(20);
    while alive(old) || alive(new) {
        assert!(Instant::now() < until, "a process is left behind");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_during_a_swap_taken_back_is_loaded_by_the_one_watcher() {
    let mut site = Site::gated().await;
    let (old, addr) = site.start().await;
    let edit = async {
        site.edit_mcp("bearer_tokens");
        // This takes the swap back.
        kill(site.new_pid(), "-KILL");
    };
    let out = site.mid_swap(edit).await;
    assert!(!out.status.success(), "{}", text(&out));
    assert_eq!(site.pid(), Some(old));
    site.wait_mcp(addr, "bearer_tokens").await;

    // Each watcher answers a SIGHUP; the first to see an edit loads it, and
    // logs that just after.
    site.wait_for("reload", || site.reloads() >= 1).await;
    let before = site.reloads();
    kill(old, "-HUP");
    site.wait_for("reload", || site.reloads() > before).await;
    site.edit_mcp("none");
    site.wait_mcp(addr, "none").await;
    site.wait_for("reload", || site.reloads() >= before + 2)
        .await;
    assert_eq!(site.reloads(), before + 2);
}

/// The new process read the config before the edit, and serves by the edit
/// from its first connection on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_during_a_swap_holds_in_the_new_process_at_once() {
    let mut site = Site::gated().await;
    let (old, addr) = site.start().await;
    let edit = async { site.edit_mcp("bearer_tokens") };
    let out = site.mid_swap(edit).await;
    assert!(out.status.success(), "{}", text(&out));
    assert_ne!(site.pid(), Some(old));
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

/// What the old process deletes after the new one read the config stays
/// deleted: storage is opened by the config as it is by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_old_process_deletes_during_a_swap_stays_deleted() {
    let mut site = Site::gated().await;
    // Disabled: a swap checks that every harness it needs is installed.
    let text = std::fs::read_to_string(&site.config).unwrap();
    let text = format!(
        "{text}\n[[accounts]]\nid = \"gone-1\"\nprovider = \"codex\"\nenabled = false\n\
         [[api_providers]]\nid = \"gone-2\"\ndialect = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:9/v1\"\napi_keys = [\"sk-mock-gone-0123456789\"]\n"
    );
    std::fs::write(&site.config, text).unwrap();
    let (old, addr) = site.start().await;
    let stored = || {
        let db = site.other_writer();
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        (
            count("SELECT COUNT(*) FROM accounts WHERE id = 'gone-1'"),
            count("SELECT COUNT(*) FROM api_provider_keys WHERE provider_id = 'gone-2'"),
        )
    };
    assert_eq!(stored(), (1, 1));
    // Accepted by the old process: a connection made after it let go waits
    // for the new one to serve.
    let kept = Kept::many(addr, 2).await;
    let delete = async {
        for (kept, path) in kept
            .into_iter()
            .zip(["accounts/gone-1", "providers/gone-2"])
        {
            let r = kept.ask_and_close("DELETE", &format!("/api/{path}")).await;
            assert_eq!(r.status, 200, "{path}: {}", r.body);
        }
        assert_eq!(stored(), (0, 0));
    };
    let out = site.mid_swap(delete).await;
    assert!(out.status.success(), "{}", self::text(&out));
    assert_ne!(site.pid(), Some(old));
    assert_eq!(stored(), (0, 0));
}

/// A hot swap keeps the data directory, and a config that does not load any
/// more is as good a reason to stay with the old process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swap_is_given_up_when_the_config_moves_the_data_or_breaks_meanwhile() {
    for (from, to, why) in [
        (
            "data_dir = ",
            "data_dir = \"elsewhere\" # ",
            "server.data_dir changed",
        ),
        ("[server]", "[server", "cannot be loaded"),
    ] {
        let mut site = Site::gated().await;
        let (old, addr) = site.start().await;
        let text = std::fs::read_to_string(&site.config).unwrap();
        let edited = text.replacen(from, to, 1);
        assert_ne!(edited, text);
        let edit = async { std::fs::write(&site.config, edited).unwrap() };
        let out = site.mid_swap(edit).await;
        assert!(!out.status.success(), "{}", self::text(&out));
        assert!(self::text(&out).contains(why), "{}", self::text(&out));
        // It would look for the router in the new directory.
        assert!(!self::text(&out).contains("--hard"), "{}", self::text(&out));
        assert_eq!(site.pid(), Some(old));
        assert!(alive(old));
        assert!(!site.dir.path().join("elsewhere").exists());
        let answer = chat(&reqwest::Client::new(), addr, "gpt-fast").await;
        assert!(answer.unwrap().contains("[DONE]"));
    }
}

impl Site {
    /// The config file's text with another `server.data_dir`.
    fn with_data_dir(&self, dir: &str) -> String {
        let text = std::fs::read_to_string(&self.config).unwrap();
        let own = text.lines().find(|l| l.starts_with("data_dir = ")).unwrap();
        text.replacen(own, &format!("data_dir = {dir:?}"), 1)
    }

    /// The router `old` refused to swap, or gave the swap up, before it let go
    /// of anything, and serves on.
    async fn assert_never_let_go(&self, old: u32, addr: SocketAddr) {
        self.wait_for("the end of the upgrade", || {
            let log = self.plain_log();
            [
                "upgrade: refused",
                "upgrade: rolled back",
                "upgrade: serving",
            ]
            .iter()
            .any(|end| log.contains(end))
        })
        .await;
        let log = self.plain_log();
        if log.contains("new_pid=") {
            // Its PID file would be in the new directory.
            self.pids.lock().push(self.new_pid());
        }
        assert!(!log.contains("upgrade: released"), "{log}");
        assert!(
            log.contains("restart the router's service instead"),
            "{log}"
        );
        assert_eq!(self.pid(), Some(old));
        assert!(alive(old));
        let answer = chat(&reqwest::Client::new(), addr, "gpt-fast").await;
        assert!(answer.unwrap().contains("[DONE]"));
    }
}

/// `systemctl reload` only sends the signal, so no command looks for the
/// router in the new directory first: a swap would serve from an empty one,
/// with no sign-ins and no record of the resets used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reload_after_the_data_dir_changed_is_refused() {
    let mut site = Site::new().await;
    let (old, addr) = site.start().await;
    std::fs::write(&site.config, site.with_data_dir("elsewhere")).unwrap();
    kill(old, "-USR2");
    site.assert_never_let_go(old, addr).await;
    assert!(!site.dir.path().join("elsewhere").exists());
    let log = site.plain_log();
    assert!(!log.contains("upgrade: started the new process"), "{log}");
}

/// The edit comes as the new process starts, before that reads the config. It
/// leaves a directory alone that is not there, or that no router runs on; the
/// old process sees the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_data_dir_changed_as_the_new_process_starts_is_refused() {
    for (exists, in_use) in [(false, false), (true, false), (true, true)] {
        let mut site = Site::new().await;
        let elsewhere = site.dir.path().join("elsewhere");
        if exists {
            std::fs::create_dir(&elsewhere).unwrap();
        }
        let _lock = in_use.then(|| DataDirLock::acquire(&elsewhere).unwrap());
        let entries = || std::fs::read_dir(&elsewhere).map_or(0, |dir| dir.count());
        let before = entries();
        // The new binary, once `bin` leads to it: it makes the edit and goes
        // on as the real one.
        let edited = site.dir.path().join("edited.toml");
        std::fs::write(&edited, site.with_data_dir("elsewhere")).unwrap();
        let next = site.dir.path().join("next.sh");
        let script = format!("#!/bin/sh\nmv edited.toml pill-router.toml\nexec {BIN:?} \"$@\"\n");
        std::fs::write(&next, script).unwrap();
        std::fs::set_permissions(&next, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        site.bin = site.dir.path().join("pill-router");
        std::os::unix::fs::symlink(BIN, &site.bin).unwrap();
        let (old, addr) = site.start().await;
        std::fs::remove_file(&site.bin).unwrap();
        std::os::unix::fs::symlink(&next, &site.bin).unwrap();

        kill(old, "-USR2");
        site.assert_never_let_go(old, addr).await;
        assert!(!edited.exists(), "the new process made no edit");
        assert_eq!(elsewhere.exists(), exists);
        assert_eq!(entries(), before);
        let ready = site.plain_log().contains("upgrade: child ready");
        assert_eq!(ready, in_use, "{}", site.log_text());
    }
}

/// Before an upgrade and in the middle of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_data_dir_written_differently_is_no_change() {
    let mut site = Site::gated().await;
    let (old, _) = site.start().await;
    std::os::unix::fs::symlink(&site.data, site.dir.path().join("link")).unwrap();
    let edit = async { std::fs::write(&site.config, site.with_data_dir("link")).unwrap() };
    let out = site.mid_swap(edit).await;
    assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
    let mut last = site.pid();
    assert_ne!(last, Some(old));
    for dir in ["data/", "./link/../data"] {
        std::fs::write(&site.config, site.with_data_dir(dir)).unwrap();
        let out = site.upgrade(&[]).await;
        assert!(out.status.success(), "{}\n{}", text(&out), site.log_text());
        assert_ne!(site.pid(), last);
        last = site.pid();
    }
}
