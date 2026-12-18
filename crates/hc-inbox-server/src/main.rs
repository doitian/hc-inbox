use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use hc_inbox_server::{Config, Server};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "The hc-inbox server")]
struct Args {
    /// Defaults to ~/.config/hc-inbox/server.toml, which may be missing.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let args = Args::parse();
    let config = match &args.config {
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
