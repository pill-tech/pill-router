//! `pill-router` single binary.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use pill_router::service::{self, SpecOptions, Target};
use pill_router::{accounts_cli, app, doctor, healthcheck, panic_hook, portal_bootstrap, upgrade};

#[derive(Parser)]
#[command(
    name = "pill-router",
    version,
    about = "ACP-first AI subscription & API router"
)]
struct Cli {
    /// Config file (TOML or JSON).
    #[arg(long, short, env = "PILL_ROUTER_CONFIG", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the router (default).
    Serve {
        /// Override `server.bind`.
        #[arg(long)]
        bind: Option<String>,
    },
    /// Speak ACP on stdio, bridged to a running router's `/acp/ws`.
    AcpStdio {
        #[arg(long, default_value = "http://127.0.0.1:8317")]
        url: String,
        /// Data-plane API key when the router requires one.
        #[arg(long, env = "PILL_ROUTER_API_KEY", hide_env_values = true)]
        token: Option<String>,
    },
    /// Speak MCP on stdio, bridged to a running router's `/mcp`.
    McpStdio {
        #[arg(long, default_value = "http://127.0.0.1:8317")]
        url: String,
        /// MCP bearer token when the router requires one.
        #[arg(long, env = "PILL_ROUTER_MCP_TOKEN", hide_env_values = true)]
        token: Option<String>,
    },
    /// Check config, data dir, vault key and harness binaries.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Run the router as a per-user background service (launchd / systemd).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// List or rename subscription accounts on a running router (over its `/mcp`).
    Accounts {
        #[command(subcommand)]
        action: AccountsAction,
    },
    /// Manage portal sign-in from the command line.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Exit 0 when a running router answers `/healthz` with 200.
    Healthcheck {
        /// URL to probe (default: `/healthz` on the address the router
        /// recorded in `<data_dir>/private/listen.addr`, else on the
        /// configured `server.bind`; wildcard addresses are probed on loopback).
        #[arg(long, env = "PILL_ROUTER_HEALTHCHECK_URL")]
        url: Option<String>,
    },
    /// Replace the running router with the binary at its configured path.
    ///
    /// By default a hot swap: the new process takes over the listening
    /// socket and no connection is refused; the old one finishes its
    /// in-flight requests. If the new process fails its checks or does not
    /// start in time, the old one keeps serving and this exits non-zero.
    Upgrade {
        /// Stop the router and have it started again instead (for critical
        /// fixes, a pending database migration, or a supervisor that cannot
        /// hot swap). Connections are refused until the new process is up.
        #[arg(long)]
        hard: bool,
        /// Seconds the new process has to be prepared (checked and
        /// started up, ready to take over); past that it is stopped and the
        /// running router serves on.
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(5..=3600))]
        timeout: u64,
    },
    /// Print the version.
    Version,
}

#[derive(clap::Args)]
struct RouterArgs {
    #[arg(long, default_value = accounts_cli::DEFAULT_URL)]
    url: String,
    /// MCP bearer token, when `auth.mcp = "bearer_tokens"`. Listing works with
    /// any token; renaming needs an admin-scoped one.
    #[arg(long, env = "PILL_ROUTER_MCP_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Print the router's JSON instead of text.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum AccountsAction {
    /// Show every account's id, provider, label, plan tier and status.
    List {
        #[command(flatten)]
        router: RouterArgs,
    },
    /// Change an account's display label. Its id, credential, grants and
    /// routing stay as they are; the label must be unique per provider.
    Rename {
        account_id: String,
        label: String,
        #[command(flatten)]
        router: RouterArgs,
    },
}

#[derive(Subcommand)]
enum AuthAction {
    /// Set the portal password and end every portal session. The router must
    /// be stopped (it holds the data directory lock).
    #[command(group(clap::ArgGroup::new("input").required(true).args(["stdin", "password_file"])))]
    SetPassword {
        /// Read the password from stdin (one trailing newline is ignored).
        #[arg(long)]
        stdin: bool,
        /// Read the password from a file (one trailing newline is ignored).
        #[arg(long, value_name = "PATH")]
        password_file: Option<PathBuf>,
        /// Create the data directory when a relative `server.data_dir` does
        /// not exist yet (otherwise refused, to avoid writing a password into
        /// a stray `data/` under the current directory).
        #[arg(long)]
        create: bool,
    },
}

#[derive(clap::Args)]
struct UnitArgs {
    /// Router binary the service runs (default: this binary).
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Log file for stdout and stderr (default on macOS: <data_dir>/logs/pill-router.log;
    /// on Linux: the journal).
    #[arg(long)]
    log_path: Option<PathBuf>,
    /// File of KEY=value lines loaded into the router's environment
    /// (e.g. PILL_ROUTER_* OAuth client settings). On macOS it is sourced by
    /// /bin/sh (POSIX shell syntax: quote values with spaces or `$`); on Linux
    /// systemd reads it as plain KEY=VALUE lines. Keep it private (chmod 600).
    #[arg(long)]
    env_file: Option<PathBuf>,
}

impl UnitArgs {
    fn options(self, config: Option<PathBuf>) -> SpecOptions {
        SpecOptions {
            config,
            binary: self.binary,
            log_path: self.log_path,
            env_file: self.env_file,
        }
    }
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Print the unit file without installing it.
    Print {
        #[command(flatten)]
        unit: UnitArgs,
        /// Render for this service manager (default: the current OS).
        #[arg(long, value_enum)]
        target: Option<Target>,
    },
    /// Write the unit file and load it.
    Install {
        #[command(flatten)]
        unit: UnitArgs,
        /// Only write the unit file.
        #[arg(long)]
        no_load: bool,
    },
    /// Unload the service and remove its unit file.
    Uninstall,
    /// Show whether the unit file exists and the service is loaded.
    Status,
}

fn init_tracing(to_stderr: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_env("PILL_ROUTER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if to_stderr {
        builder.with_writer(std::io::stderr).init();
    } else {
        builder.init();
    }
}

fn main() -> anyhow::Result<()> {
    panic_hook::install();
    let cli = Cli::parse();
    // A listening socket handed to `serve` (hot-swap upgrade, socket
    // activation) is taken before the runtime starts any thread: taking it
    // edits the environment.
    let inherited = match cli.cmd {
        None | Some(Cmd::Serve { .. }) => {
            init_tracing(false);
            Some(pill_router::handover::take_inherited_listener())
        }
        Some(_) => None,
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(cli, inherited))
}

async fn run(
    cli: Cli,
    inherited: Option<anyhow::Result<Option<std::net::TcpListener>>>,
) -> anyhow::Result<()> {
    match cli.cmd.unwrap_or(Cmd::Serve { bind: None }) {
        Cmd::Serve { bind } => {
            app::serve(cli.config.as_deref(), bind, inherited.unwrap_or(Ok(None))).await
        }
        Cmd::AcpStdio { url, token } => {
            // stdout carries protocol frames; logs go to stderr.
            init_tracing(true);
            pill_router_acp::bridge_stdio_to_ws(&url, token)
                .await
                .map_err(|e| anyhow::anyhow!("acp bridge: {e}"))
        }
        Cmd::McpStdio { url, token } => {
            init_tracing(true);
            let bridge = pill_router_mcp::StdioBridge::new(&url, token);
            bridge.run(tokio::io::stdin(), tokio::io::stdout()).await?;
            Ok(())
        }
        Cmd::Doctor { json } => {
            let checks = doctor::run(cli.config.as_deref());
            if json {
                println!("{}", serde_json::to_string_pretty(&checks)?);
            } else {
                for c in &checks {
                    println!("{} {:<22} {}", doctor::status_label(c), c.name, c.detail);
                }
            }
            if checks.iter().all(|c| c.ok) {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        Cmd::Service { action } => match action {
            ServiceAction::Print { unit, target } => {
                service::print(target, &unit.options(cli.config))
            }
            ServiceAction::Install { unit, no_load } => {
                service::install(&unit.options(cli.config), !no_load)
            }
            ServiceAction::Uninstall => service::uninstall(),
            ServiceAction::Status => service::status(),
        },
        Cmd::Accounts { action } => {
            init_tracing(true);
            let out = match action {
                AccountsAction::List { router } => {
                    let client = accounts_cli::McpClient::new(&router.url, router.token)?;
                    accounts_cli::list(&client, router.json).await?
                }
                AccountsAction::Rename {
                    account_id,
                    label,
                    router,
                } => {
                    let client = accounts_cli::McpClient::new(&router.url, router.token)?;
                    accounts_cli::rename(&client, &account_id, &label, router.json).await?
                }
            };
            print!("{out}");
            Ok(())
        }
        Cmd::Auth { action } => match action {
            AuthAction::SetPassword {
                stdin,
                password_file,
                create,
            } => {
                use std::io::IsTerminal;
                init_tracing(true);
                if stdin && std::io::stdin().is_terminal() {
                    anyhow::bail!(
                        "refusing to read password from an interactive terminal (it would echo); pipe it via stdin or use --password-file <path>"
                    );
                }
                let config = app::load_config(cli.config.as_deref())?;
                let data_dir = config.current().server.data_dir.clone();
                let shown = std::path::absolute(&data_dir).unwrap_or_else(|_| data_dir.clone());
                println!("Using data directory: {}", shown.display());
                let existed = data_dir.exists();
                if !existed && data_dir.is_relative() && !create {
                    anyhow::bail!(
                        "server.data_dir {:?} is relative and {} does not exist; run this from the directory the router runs in (e.g. `cd` to the config directory), set an absolute data_dir in the config, or pass --create",
                        data_dir.display().to_string(),
                        shown.display()
                    );
                }
                let password = match (stdin, password_file) {
                    (true, None) => portal_bootstrap::read_password_stdin(std::io::stdin().lock())?,
                    (false, Some(path)) => portal_bootstrap::read_password_file(&path)?,
                    _ => anyhow::bail!("pass exactly one of --stdin or --password-file <path>"),
                };
                let db = app::open_database(&config)?;
                portal_bootstrap::set_portal_password(&db, password.expose())?;
                if !existed {
                    println!("Initialized a new database in {}.", shown.display());
                }
                println!("Portal password updated; existing portal sessions were signed out.");
                if config.current().auth.portal
                    != pill_router_core::config::PortalAuthMode::Password
                {
                    println!(
                        "Note: auth.portal is not \"password\"; sign-in is off until you enable it."
                    );
                }
                Ok(())
            }
        },
        Cmd::Healthcheck { url } => {
            let url = match url {
                Some(u) => u,
                None => healthcheck_url(cli.config.clone())?,
            };
            match healthcheck::check(&url, healthcheck::DEFAULT_TIMEOUT).await {
                Ok(()) => Ok(()),
                Err(e) => {
                    eprintln!("unhealthy: {e}");
                    std::process::exit(1)
                }
            }
        }
        Cmd::Upgrade { hard, timeout } => {
            let opts = upgrade::Options {
                hard,
                timeout: std::time::Duration::from_secs(timeout),
            };
            match upgrade::run(cli.config.as_deref(), &opts).await {
                Ok(()) => Ok(()),
                Err(e) => {
                    eprintln!("{e:#}");
                    std::process::exit(1)
                }
            }
        }
        Cmd::Version => {
            println!("pill-router {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

/// Default healthcheck URL: the address a running router recorded in
/// `<data_dir>/private/listen.addr`, else `server.bind` from the config (same
/// path as `serve`). A broken config falls back to the defaults (a running
/// router keeps its last good config). Read-only: nothing is created.
fn healthcheck_url(config: Option<PathBuf>) -> anyhow::Result<String> {
    let path = config.unwrap_or_else(|| PathBuf::from("pill-router.toml"));
    let server = if path.exists() {
        match pill_router_core::RouterConfig::load(&path) {
            Ok(c) => c.server,
            Err(e) => {
                eprintln!("warning: {}: {e}; probing the default bind", path.display());
                pill_router_core::config::ServerConfig::default()
            }
        }
    } else {
        pill_router_core::config::ServerConfig::default()
    };
    if let Ok(addr) = std::fs::read_to_string(app::listen_addr_path(&server.data_dir)) {
        let addr = addr.trim();
        if !addr.is_empty() {
            match healthcheck::url_for_bind(addr) {
                Ok(url) => return Ok(url),
                Err(e) => eprintln!("warning: ignoring recorded listen address: {e}"),
            }
        }
    }
    healthcheck::url_for_bind(&server.bind)
}
