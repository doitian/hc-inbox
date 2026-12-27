mod service;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use hc_inbox_server::{Config, Server};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(version, about = "The hc-inbox server")]
struct Args {
    /// Defaults to ~/.config/hc-inbox/server.toml, which may be missing.
    #[arg(long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,
    /// Writes the log to FILE, appending, instead of stderr. The Windows service sets it.
    #[arg(long, value_name = "FILE", hide = true)]
    log_file: Option<PathBuf>,
    /// Sets a variable before anything else runs. The Windows service sets them, as Task
    /// Scheduler can't.
    #[arg(long = "env", value_name = "NAME=VALUE", value_parser = parse_env, hide = true)]
    env: Vec<(String, String)>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server as a launchd agent (macOS), a systemd user unit (Linux) or a Task Scheduler
    /// task (Windows)
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
}

fn parse_env(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.to_owned(), value.to_owned())),
        _ => Err(format!("{text:?} is not NAME=VALUE")),
    }
}

/// Cap async worker threads for a local single-user daemon; disk I/O runs on `spawn_blocking`.
const MAX_WORKER_THREADS: usize = 2;

fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|cpus| cpus.get().min(MAX_WORKER_THREADS))
        .unwrap_or(MAX_WORKER_THREADS)
}

fn main() -> Result<()> {
    let args = Args::parse();
    for (name, value) in &args.env {
        // SAFETY: no other thread runs yet.
        unsafe { std::env::set_var(name, value) };
    }
    match args.command {
        Some(Command::Service { action }) => service::run(action, args.config.as_deref()),
        None => tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads())
            .enable_all()
            .build()?
            .block_on(serve(args.config, args.log_file)),
    }
}

async fn serve(config: Option<PathBuf>, log_file: Option<PathBuf>) -> Result<()> {
    let logs = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()));
    match log_file {
        Some(path) => {
            if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                hc_inbox_server::create_private_dir(dir)?;
            }
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .with_context(|| format!("open {}", path.display()))?;
            logs.with_writer(Mutex::new(file)).with_ansi(false).init();
        }
        None => logs
            .with_writer(std::io::stderr)
            .with_ansi(std::io::stderr().is_terminal())
            .init(),
    }

    let config = match &config {
        Some(path) => Config::load(path)?,
        None => Config::load_default()?,
    };
    let server = Server::bind(&config).await?;
    tracing::info!(socket = %server.socket_path().display(), "listening");
    if let Some(addr) = server.tcp_addr() {
        tracing::info!(%addr, "listening on TCP");
    }

    let terminated = terminated()?;
    server
        .run(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminated => {}
            }
            tracing::info!("shutting down");
        })
        .await
}

#[cfg(unix)]
fn terminated() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        terminate.recv().await;
    })
}

/// The console closing, the user logging off, the machine shutting down, or `service stop`.
#[cfg(windows)]
fn terminated() -> Result<impl Future<Output = ()>> {
    use tokio::signal::windows::{ctrl_close, ctrl_logoff, ctrl_shutdown};

    let (mut close, mut logoff, mut shutdown) = (ctrl_close()?, ctrl_logoff()?, ctrl_shutdown()?);
    let stop = hc_inbox_server::stop_requested()?;
    Ok(async move {
        tokio::select! {
            _ = close.recv() => {}
            _ = logoff.recv() => {}
            _ = shutdown.recv() => {}
            _ = stop => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_worker_threads_are_bounded() {
        let workers = worker_threads();
        assert!((1..=MAX_WORKER_THREADS).contains(&workers), "{workers}");
    }
}
