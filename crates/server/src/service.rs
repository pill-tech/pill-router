//! `pill-router service`: run the router as a per-user background service.
//!
//! - macOS: a launchd agent, `~/Library/LaunchAgents/dev.pill.router.plist`
//!   (`RunAtLoad`, `KeepAlive`, `ThrottleInterval = 10`, logs under `data_dir`).
//! - Linux: a systemd user unit, `~/.config/systemd/user/pill-router.service`
//!   (`Type=notify`, `Restart=on-failure`, `RestartSec=5`; `systemctl --user
//!   reload` is a hot-swap upgrade, `restart` a hard one).
//!
//! Rendering is pure (and tested for both targets on any OS); only `install`,
//! `uninstall` and `status` touch the user's service manager.

use anyhow::{Context, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

/// launchd label of the macOS agent.
pub const LAUNCHD_LABEL: &str = "dev.pill.router";
/// systemd user unit name on Linux.
pub const SYSTEMD_UNIT: &str = "pill-router.service";

/// Service manager to render for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Target {
    /// launchd agent (macOS).
    Macos,
    /// systemd user unit (Linux).
    Linux,
}

impl Target {
    /// The service manager of the running OS, if supported.
    pub fn host() -> Option<Target> {
        if cfg!(target_os = "macos") {
            Some(Target::Macos)
        } else if cfg!(target_os = "linux") {
            Some(Target::Linux)
        } else {
            None
        }
    }

    /// Where the unit file lives under `home`.
    pub fn unit_path(self, home: &Path) -> PathBuf {
        match self {
            Target::Macos => home
                .join("Library/LaunchAgents")
                .join(format!("{LAUNCHD_LABEL}.plist")),
            Target::Linux => home.join(".config/systemd/user").join(SYSTEMD_UNIT),
        }
    }
}

/// Everything a unit file needs. All paths should be absolute.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitSpec {
    pub binary: PathBuf,
    pub config: Option<PathBuf>,
    pub working_dir: PathBuf,
    /// Log file (stdout + stderr). `None` on Linux means the journal.
    pub log_path: Option<PathBuf>,
    /// `KEY=value` lines loaded into the router's environment.
    pub env_file: Option<PathBuf>,
    /// `PATH` for the service, so harness binaries resolve as they do in a shell.
    pub path_env: Option<String>,
}

impl UnitSpec {
    /// Refuse values a unit file cannot carry safely: a newline (or carriage
    /// return) in any path or `PATH` would start a new directive.
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut fields: Vec<(&str, String)> = vec![
            ("binary", self.binary.display().to_string()),
            ("working directory", self.working_dir.display().to_string()),
        ];
        if let Some(c) = &self.config {
            fields.push(("config path", c.display().to_string()));
        }
        if let Some(l) = &self.log_path {
            fields.push(("log path", l.display().to_string()));
        }
        if let Some(e) = &self.env_file {
            fields.push(("env file", e.display().to_string()));
        }
        if let Some(p) = &self.path_env {
            fields.push(("PATH", p.clone()));
        }
        for (what, v) in fields {
            if v.contains(['\n', '\r']) {
                bail!("the {what} contains a newline, which a service unit cannot hold: {v:?}");
            }
        }
        Ok(())
    }

    /// `binary [--config <path>] serve`.
    pub fn command(&self) -> Vec<String> {
        let mut args = vec![self.binary.display().to_string()];
        if let Some(c) = &self.config {
            args.push("--config".into());
            args.push(c.display().to_string());
        }
        args.push("serve".into());
        args
    }
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// POSIX shell single-quoting.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// launchd property list for `spec`.
pub fn render_launchd(spec: &UnitSpec) -> String {
    let s = |v: &str| format!("<string>{}</string>", xml_escape(v));
    // launchd has no EnvironmentFile: source it in a shell, then exec the router.
    let argv = match &spec.env_file {
        Some(env) => {
            let cmd: Vec<String> = spec.command().iter().map(|a| sh_quote(a)).collect();
            vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                format!(
                    "set -a; . {}; set +a; exec {}",
                    sh_quote(&env.display().to_string()),
                    cmd.join(" ")
                ),
            ]
        }
        None => spec.command(),
    };
    let mut x = String::new();
    x.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    x.push_str("<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n");
    x.push_str("<plist version=\"1.0\">\n<dict>\n");
    x.push_str(&format!("  <key>Label</key>\n  {}\n", s(LAUNCHD_LABEL)));
    x.push_str("  <key>ProgramArguments</key>\n  <array>\n");
    for a in &argv {
        x.push_str(&format!("    {}\n", s(a)));
    }
    x.push_str("  </array>\n");
    x.push_str(&format!(
        "  <key>WorkingDirectory</key>\n  {}\n",
        s(&spec.working_dir.display().to_string())
    ));
    if let Some(p) = &spec.path_env {
        x.push_str("  <key>EnvironmentVariables</key>\n  <dict>\n");
        x.push_str(&format!("    <key>PATH</key>\n    {}\n", s(p)));
        x.push_str("  </dict>\n");
    }
    x.push_str("  <key>RunAtLoad</key>\n  <true/>\n");
    x.push_str("  <key>KeepAlive</key>\n  <true/>\n");
    x.push_str("  <key>ThrottleInterval</key>\n  <integer>10</integer>\n");
    x.push_str("  <key>ProcessType</key>\n  <string>Background</string>\n");
    if let Some(log) = &spec.log_path {
        let log = log.display().to_string();
        x.push_str(&format!("  <key>StandardOutPath</key>\n  {}\n", s(&log)));
        x.push_str(&format!("  <key>StandardErrorPath</key>\n  {}\n", s(&log)));
    }
    x.push_str("</dict>\n</plist>\n");
    x
}

/// A path for systemd settings that take the rest of the line as one path
/// (`WorkingDirectory=`, `EnvironmentFile=`, `StandardOutput=append:`): only
/// `%` specifiers need escaping; quotes would become part of the path.
fn systemd_path(s: &str) -> String {
    s.replace('%', "%%")
}

/// One quoted `Environment=` assignment. systemd does not expand `$` there.
fn systemd_env(s: &str) -> String {
    format!(
        "\"{}\"",
        s.replace('\\', r"\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

/// Quote one systemd `ExecStart` word (`$` is expanded there, so it is doubled).
fn systemd_quote(s: &str) -> String {
    let escaped = s
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    if escaped.is_empty() || escaped.contains(|c: char| c.is_whitespace() || c == ';' || c == '\'')
    {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

/// systemd user unit for `spec`.
pub fn render_systemd(spec: &UnitSpec) -> String {
    let exec: Vec<String> = spec.command().iter().map(|a| systemd_quote(a)).collect();
    let mut u = String::new();
    u.push_str("[Unit]\n");
    u.push_str("Description=pill-router (ACP-first subscription & API router)\n");
    u.push_str("After=network-online.target\n");
    u.push_str("Wants=network-online.target\n\n");
    u.push_str("[Service]\n");
    // The router says when it is ready, and a hot-swap upgrade
    // (`systemctl reload`, `pill-router upgrade`) hands the main process
    // over to the new one it starts (`NotifyAccess=all`, `MAINPID=`).
    u.push_str("Type=notify\n");
    u.push_str("NotifyAccess=all\n");
    u.push_str(&format!("ExecStart={}\n", exec.join(" ")));
    u.push_str("ExecReload=/bin/kill -USR2 $MAINPID\n");
    u.push_str(&format!(
        "WorkingDirectory={}\n",
        systemd_path(&spec.working_dir.display().to_string())
    ));
    if let Some(p) = &spec.path_env {
        u.push_str(&format!(
            "Environment={}\n",
            systemd_env(&format!("PATH={p}"))
        ));
    }
    if let Some(env) = &spec.env_file {
        u.push_str(&format!(
            "EnvironmentFile={}\n",
            systemd_path(&env.display().to_string())
        ));
    }
    u.push_str("Restart=on-failure\n");
    u.push_str("RestartSec=5\n");
    if let Some(log) = &spec.log_path {
        let log = systemd_path(&log.display().to_string());
        u.push_str(&format!("StandardOutput=append:{log}\n"));
        u.push_str(&format!("StandardError=append:{log}\n"));
    }
    u.push_str("\n[Install]\nWantedBy=default.target\n");
    u
}

pub fn render(target: Target, spec: &UnitSpec) -> String {
    match target {
        Target::Macos => render_launchd(spec),
        Target::Linux => render_systemd(spec),
    }
}

/// Command-line options shared by `print` and `install`.
#[derive(Debug, Clone, Default)]
pub struct SpecOptions {
    pub config: Option<PathBuf>,
    pub binary: Option<PathBuf>,
    pub log_path: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
}

fn absolute(p: &Path) -> anyhow::Result<PathBuf> {
    std::path::absolute(p).with_context(|| format!("resolving {}", p.display()))
}

/// Build the unit spec from CLI options and the environment: the config's
/// directory becomes the working directory (so a relative `data_dir` means
/// the same thing as in a shell), and launchd logs default to
/// `<data_dir>/logs/pill-router.log`.
pub fn build_spec(target: Target, opts: &SpecOptions) -> anyhow::Result<UnitSpec> {
    let binary = match &opts.binary {
        Some(b) => absolute(b)?,
        None => std::env::current_exe().context("locating the pill-router binary")?,
    };
    let config = match &opts.config {
        Some(c) => Some(absolute(c)?),
        None => {
            let default = Path::new("pill-router.toml");
            if default.exists() {
                Some(absolute(default)?)
            } else {
                None
            }
        }
    };
    let working_dir = match config.as_deref().and_then(Path::parent) {
        Some(d) => d.to_path_buf(),
        None => std::env::current_dir().context("reading the current directory")?,
    };
    let data_dir = match &config {
        Some(c) if c.exists() => {
            pill_router_core::RouterConfig::load(c)
                .with_context(|| format!("loading {}", c.display()))?
                .server
                .data_dir
        }
        _ => pill_router_core::RouterConfig::default().server.data_dir,
    };
    let data_dir = if data_dir.is_absolute() {
        data_dir
    } else {
        working_dir.join(data_dir)
    };
    let log_path = match (&opts.log_path, target) {
        (Some(l), _) => Some(absolute(l)?),
        (None, Target::Macos) => Some(data_dir.join("logs").join("pill-router.log")),
        (None, Target::Linux) => None,
    };
    let env_file = opts.env_file.as_deref().map(absolute).transpose()?;
    let spec = UnitSpec {
        binary,
        config,
        working_dir,
        log_path,
        env_file,
        path_env: std::env::var("PATH").ok().filter(|p| !p.is_empty()),
    };
    spec.validate()?;
    Ok(spec)
}

/// A warning when `env_file` is readable by group or others (it usually
/// holds OAuth client secrets).
#[cfg(unix)]
fn env_file_permission_warning(env_file: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(env_file).ok()?.permissions().mode();
    (mode & 0o077 != 0).then(|| {
        format!(
            "warning: {} is readable by other users (mode {:o}); run `chmod 600` on it",
            env_file.display(),
            mode & 0o777
        )
    })
}

#[cfg(not(unix))]
fn env_file_permission_warning(_: &Path) -> Option<String> {
    None
}

/// `launchctl bootstrap`, retried briefly: right after `bootout` launchd may
/// still be tearing the old job down and refuse the new one.
fn launchd_bootstrap(domain: &str, plist: &str) -> anyhow::Result<()> {
    const ATTEMPTS: u32 = 5;
    let mut attempt = 1;
    loop {
        match run_checked("launchctl", &["bootstrap", domain, plist]) {
            Ok(()) => return Ok(()),
            Err(e) if attempt >= ATTEMPTS => return Err(e),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    }
}

fn home_dir() -> anyhow::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn host_target() -> anyhow::Result<Target> {
    Target::host().context("service install supports macOS (launchd) and Linux (systemd) only")
}

fn uid() -> anyhow::Result<String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .context("running `id -u`")?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<std::process::Output> {
    Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("running `{cmd}`"))
}

fn run_checked(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let out = run(cmd, args)?;
    if !out.status.success() {
        bail!(
            "`{cmd} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Command that restarts the installed service.
pub fn restart_hint(target: Target) -> String {
    match target {
        Target::Macos => format!("launchctl kickstart -k gui/$(id -u)/{LAUNCHD_LABEL}"),
        Target::Linux => format!("systemctl --user restart {SYSTEMD_UNIT}"),
    }
}

/// `pill-router service print`.
pub fn print(target: Option<Target>, opts: &SpecOptions) -> anyhow::Result<()> {
    let target = match target {
        Some(t) => t,
        None => host_target()?,
    };
    print!("{}", render(target, &build_spec(target, opts)?));
    Ok(())
}

/// `pill-router service install`.
pub fn install(opts: &SpecOptions, load: bool) -> anyhow::Result<()> {
    let target = host_target()?;
    let spec = build_spec(target, opts)?;
    if let Some(w) = spec
        .env_file
        .as_deref()
        .and_then(env_file_permission_warning)
    {
        eprintln!("{w}");
    }
    let path = target.unit_path(&home_dir()?);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if let Some(dir) = spec.log_path.as_deref().and_then(Path::parent) {
        pill_router_core::layout::create_private_dir(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(&path, render(target, &spec))
        .with_context(|| format!("writing {}", path.display()))?;
    println!("wrote {}", path.display());
    if !load {
        println!("not loaded (--no-load)");
        return Ok(());
    }
    let p = path.display().to_string();
    match target {
        Target::Macos => {
            let domain = format!("gui/{}", uid()?);
            // Replace a previously loaded copy; a missing one is fine.
            let _ = run("launchctl", &["bootout", &domain, &p]);
            launchd_bootstrap(&domain, &p)?;
        }
        Target::Linux => {
            run_checked("systemctl", &["--user", "daemon-reload"])?;
            run_checked("systemctl", &["--user", "enable", "--now", SYSTEMD_UNIT])?;
        }
    }
    println!("loaded; restart with: {}", restart_hint(target));
    if let Some(log) = &spec.log_path {
        println!("logs: {}", log.display());
    }
    Ok(())
}

/// `pill-router service uninstall`.
pub fn uninstall() -> anyhow::Result<()> {
    let target = host_target()?;
    let path = target.unit_path(&home_dir()?);
    let p = path.display().to_string();
    match target {
        Target::Macos => {
            let _ = run("launchctl", &["bootout", &format!("gui/{}", uid()?), &p]);
        }
        Target::Linux => {
            let _ = run("systemctl", &["--user", "disable", "--now", SYSTEMD_UNIT]);
        }
    }
    if path.exists() {
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        println!("removed {}", path.display());
    } else {
        println!("not installed ({} does not exist)", path.display());
    }
    if target == Target::Linux {
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
    Ok(())
}

/// `pill-router service status`.
pub fn status() -> anyhow::Result<()> {
    let target = host_target()?;
    let path = target.unit_path(&home_dir()?);
    let installed = path.exists();
    println!(
        "unit file: {} ({})",
        path.display(),
        if installed { "present" } else { "missing" }
    );
    match target {
        Target::Macos => {
            let out = run(
                "launchctl",
                &["print", &format!("gui/{}/{LAUNCHD_LABEL}", uid()?)],
            )?;
            let text = String::from_utf8_lossy(&out.stdout);
            let state = text
                .lines()
                .find_map(|l| l.trim().strip_prefix("state = "))
                .unwrap_or("unknown");
            if out.status.success() {
                println!("launchd: loaded (state {state})");
            } else {
                println!("launchd: not loaded");
            }
        }
        Target::Linux => {
            let out = run("systemctl", &["--user", "is-active", SYSTEMD_UNIT])?;
            let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
            println!(
                "systemd: {}",
                if state.is_empty() { "unknown" } else { &state }
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> UnitSpec {
        UnitSpec {
            binary: PathBuf::from("/opt/pill router/bin/pill-router"),
            config: Some(PathBuf::from("/srv/pr/config & co.toml")),
            working_dir: PathBuf::from("/srv/pr"),
            log_path: Some(PathBuf::from("/srv/pr/data/logs/pill-router.log")),
            env_file: None,
            path_env: Some("/usr/local/bin:/usr/bin:/bin".into()),
        }
    }

    #[test]
    fn launchd_plist_escapes_and_keeps_alive() {
        let x = render_launchd(&spec());
        assert!(x.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(x.contains("<key>Label</key>\n  <string>dev.pill.router</string>"));
        assert!(x.contains("<string>/opt/pill router/bin/pill-router</string>"));
        assert!(x.contains("<string>--config</string>"));
        assert!(x.contains("<string>/srv/pr/config &amp; co.toml</string>"));
        assert!(!x.contains("config & co"));
        assert!(x.contains("<string>serve</string>"));
        assert!(x.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(x.contains("<key>KeepAlive</key>\n  <true/>"));
        assert!(x.contains("<key>ThrottleInterval</key>\n  <integer>10</integer>"));
        assert!(x.contains("<key>WorkingDirectory</key>\n  <string>/srv/pr</string>"));
        assert!(x.contains("<key>PATH</key>\n    <string>/usr/local/bin:/usr/bin:/bin</string>"));
        assert_eq!(
            x.matches("<string>/srv/pr/data/logs/pill-router.log</string>")
                .count(),
            2
        );
        // Well formed: every opened element is closed.
        for tag in ["dict", "array", "plist"] {
            assert_eq!(
                x.matches(&format!("<{tag}")).count(),
                x.matches(&format!("</{tag}>")).count(),
                "{tag}"
            );
        }
    }

    #[test]
    fn launchd_env_file_is_sourced_by_a_shell_wrapper() {
        let mut s = spec();
        s.env_file = Some(PathBuf::from("/srv/pr/it's.env"));
        let x = render_launchd(&s);
        assert!(x.contains("<string>/bin/sh</string>\n    <string>-c</string>"));
        assert!(x.contains(
            "set -a; . &apos;/srv/pr/it&apos;\\&apos;&apos;s.env&apos;; set +a; exec &apos;/opt/pill router/bin/pill-router&apos; &apos;--config&apos; &apos;/srv/pr/config &amp; co.toml&apos; &apos;serve&apos;"
        ), "{x}");
    }

    #[test]
    fn systemd_unit_restarts_on_failure_and_quotes_paths() {
        let mut s = spec();
        s.env_file = Some(PathBuf::from("/srv/pr/router.env"));
        let u = render_systemd(&s);
        assert!(u.contains(
            "ExecStart=\"/opt/pill router/bin/pill-router\" --config \"/srv/pr/config & co.toml\" serve\n"
        ), "{u}");
        assert!(u.contains("WorkingDirectory=/srv/pr\n"));
        assert!(u.contains("EnvironmentFile=/srv/pr/router.env\n"));
        assert!(u.contains("Environment=\"PATH=/usr/local/bin:/usr/bin:/bin\"\n"));
        assert!(u.contains("Restart=on-failure\nRestartSec=5\n"));
        assert!(u.contains("StandardOutput=append:/srv/pr/data/logs/pill-router.log\n"));
        assert!(u.contains("[Install]\nWantedBy=default.target\n"));

        s.log_path = None;
        s.config = None;
        s.env_file = None;
        let u = render_systemd(&s);
        assert!(!u.contains("StandardOutput"));
        assert!(!u.contains("EnvironmentFile"));
        assert!(u.contains("ExecStart=\"/opt/pill router/bin/pill-router\" serve\n"));
    }

    /// The whole unit: `Type=notify` (the router reports ready, and a hot
    /// swap hands the main PID over), `NotifyAccess=all` (the new process
    /// may say so itself) and `reload` = hot-swap upgrade.
    #[test]
    fn systemd_unit_snapshot_hot_swaps_on_reload() {
        let mut s = spec();
        s.log_path = None;
        s.env_file = None;
        assert_eq!(
            render_systemd(&s),
            "[Unit]\n\
             Description=pill-router (ACP-first subscription & API router)\n\
             After=network-online.target\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             Type=notify\n\
             NotifyAccess=all\n\
             ExecStart=\"/opt/pill router/bin/pill-router\" --config \"/srv/pr/config & co.toml\" serve\n\
             ExecReload=/bin/kill -USR2 $MAINPID\n\
             WorkingDirectory=/srv/pr\n\
             Environment=\"PATH=/usr/local/bin:/usr/bin:/bin\"\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        );
    }

    #[test]
    fn systemd_specifiers_and_variables_are_escaped() {
        assert_eq!(systemd_quote("/a/b"), "/a/b");
        assert_eq!(systemd_quote("/a b"), "\"/a b\"");
        assert_eq!(systemd_quote("50%"), "50%%");
        assert_eq!(systemd_quote("$HOME"), "$$HOME");
        assert_eq!(systemd_quote("a\"b"), "a\\\"b");
        assert_eq!(systemd_path("/a b/50%/$x"), "/a b/50%%/$x");
        assert_eq!(systemd_env("PATH=/a b:$x%"), "\"PATH=/a b:$x%%\"");
        assert_eq!(systemd_env(r#"K=a"b\c"#), r#""K=a\"b\\c""#);
    }

    #[test]
    fn systemd_paths_with_spaces_percent_and_dollar_stay_literal() {
        let s = UnitSpec {
            binary: PathBuf::from("/opt/pr $x/bin/pill-router"),
            config: Some(PathBuf::from("/srv/my pr/100%/c.toml")),
            working_dir: PathBuf::from("/srv/my pr/100%"),
            log_path: Some(PathBuf::from("/srv/my pr/100%/$logs/r.log")),
            env_file: Some(PathBuf::from("/srv/my pr/100%/r $1.env")),
            path_env: Some("/opt/my bin:/usr/bin:$HOME%".into()),
        };
        s.validate().unwrap();
        let u = render_systemd(&s);
        assert!(u.contains("WorkingDirectory=/srv/my pr/100%%\n"), "{u}");
        assert!(
            u.contains("EnvironmentFile=/srv/my pr/100%%/r $1.env\n"),
            "{u}"
        );
        assert!(
            u.contains("StandardOutput=append:/srv/my pr/100%%/$logs/r.log\n"),
            "{u}"
        );
        assert!(
            u.contains("StandardError=append:/srv/my pr/100%%/$logs/r.log\n"),
            "{u}"
        );
        assert!(
            u.contains("Environment=\"PATH=/opt/my bin:/usr/bin:$HOME%%\"\n"),
            "{u}"
        );
        assert!(u.contains(
            "ExecStart=\"/opt/pr $$x/bin/pill-router\" --config \"/srv/my pr/100%%/c.toml\" serve\n"
        ), "{u}");
    }

    #[test]
    fn newlines_in_unit_values_are_rejected() {
        let base = spec();
        base.validate().unwrap();
        let cases: Vec<UnitSpec> = vec![
            UnitSpec {
                binary: PathBuf::from("/bin/x\nExecStartPre=/bin/evil"),
                ..base.clone()
            },
            UnitSpec {
                working_dir: PathBuf::from("/srv/a\rb"),
                ..base.clone()
            },
            UnitSpec {
                config: Some(PathBuf::from("/c\n.toml")),
                ..base.clone()
            },
            UnitSpec {
                log_path: Some(PathBuf::from("/l\n.log")),
                ..base.clone()
            },
            UnitSpec {
                env_file: Some(PathBuf::from("/e\n.env")),
                ..base.clone()
            },
            UnitSpec {
                path_env: Some("/usr/bin\nExecStartPre=/bin/evil".into()),
                ..base.clone()
            },
        ];
        for c in cases {
            let err = c.validate().unwrap_err().to_string();
            assert!(err.contains("newline"), "{err}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn env_file_readable_by_others_warns() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("r.env");
        std::fs::write(&f, "A=1\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            env_file_permission_warning(&f)
                .unwrap()
                .contains("chmod 600")
        );
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(env_file_permission_warning(&f).is_none());
        assert!(env_file_permission_warning(&d.path().join("missing")).is_none());
    }

    #[test]
    fn unit_paths_per_target() {
        let home = Path::new("/home/u");
        assert_eq!(
            Target::Macos.unit_path(home),
            PathBuf::from("/home/u/Library/LaunchAgents/dev.pill.router.plist")
        );
        assert_eq!(
            Target::Linux.unit_path(home),
            PathBuf::from("/home/u/.config/systemd/user/pill-router.service")
        );
        assert!(restart_hint(Target::Macos).contains("kickstart -k"));
        assert!(restart_hint(Target::Linux).contains("systemctl --user restart"));
    }

    #[test]
    fn build_spec_resolves_config_dir_and_log_under_data_dir() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("router.toml");
        std::fs::write(&cfg, "[server]\ndata_dir = \"state\"\n").unwrap();
        let opts = SpecOptions {
            config: Some(cfg.clone()),
            binary: Some(PathBuf::from("/opt/pr/pill-router")),
            log_path: None,
            env_file: Some(d.path().join("x.env")),
        };
        let s = build_spec(Target::Macos, &opts).unwrap();
        assert_eq!(s.config.as_deref(), Some(cfg.as_path()));
        assert_eq!(s.working_dir, d.path());
        assert_eq!(s.binary, PathBuf::from("/opt/pr/pill-router"));
        assert_eq!(
            s.log_path.unwrap(),
            d.path().join("state/logs/pill-router.log")
        );
        assert_eq!(s.env_file.unwrap(), d.path().join("x.env"));
        // Linux logs to the journal unless a log path is given.
        assert!(build_spec(Target::Linux, &opts).unwrap().log_path.is_none());
        let with_log = SpecOptions {
            log_path: Some(d.path().join("r.log")),
            ..opts
        };
        assert_eq!(
            build_spec(Target::Linux, &with_log)
                .unwrap()
                .log_path
                .unwrap(),
            d.path().join("r.log")
        );
    }
}
