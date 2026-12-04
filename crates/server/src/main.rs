//! `pill-router` single binary.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

use pill_router::{app, doctor};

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
    /// Print the version.
    Version,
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Serve { bind: None }) {
        Cmd::Serve { bind } => {
            init_tracing(false);
            app::serve(cli.config.as_deref(), bind).await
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
                    println!(
                        "{} {:<22} {}",
                        if c.ok { "ok  " } else { "FAIL" },
                        c.name,
                        c.detail
                    );
                }
            }
            if checks.iter().all(|c| c.ok) {
                Ok(())
            } else {
                std::process::exit(1)
            }
        }
        Cmd::Version => {
            println!("pill-router {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}
