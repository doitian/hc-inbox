mod service;

use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use hc_inbox_server::{Config, Server};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "The hc-inbox server")]
struct Args {
    /// Defaults to ~/.config/hc-inbox/server.toml, which may be missing.
    #[arg(long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server as a launchd agent (macOS) or a systemd user unit (Linux)
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
}

fn main() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Some(Command::Service { action }) => service::run(action, args.config.as_deref()),
        None => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(serve(args.config)),
    }
}

async fn serve(config: Option<PathBuf>) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    let config = match &config {
        Some(path) => Config::load(path)?,
        None => Config::load_default()?,
    };
    let server = Server::bind(&config).await?;
    tracing::info!(socket = %server.socket_path().display(), "listening");
    if let Some(addr) = server.tcp_addr() {
        tracing::info!(%addr, "listening on TCP");
    }

    let mut terminate = signal(SignalKind::terminate())?;
    server
        .run(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            tracing::info!("shutting down");
        })
        .await
}
