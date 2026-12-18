//! The hc-inbox server: owns the message database and serves the API on a Unix socket and,
//! optionally, on TCP with a bearer token.

pub mod config;
mod http;
pub mod store;

use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, bail};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::watch;

pub use config::Config;
pub use store::Store;

/// A server with its database open and its listeners bound.
pub struct Server {
    store: Arc<Store>,
    socket_path: PathBuf,
    unix: UnixListener,
    tcp: Option<(TcpListener, Arc<str>)>,
}

impl Server {
    /// Opens the database before touching the socket: the database's lock proves no other
    /// server uses it, so a socket file left behind can be replaced.
    pub async fn bind(config: &Config) -> Result<Self> {
        let token = match config.listen {
            Some(_) => Some(config.token()?.ok_or_else(|| {
                anyhow!("listen is set but there is no token: set token_file, or the variable named by token_env (default HC_INBOX_TOKEN)")
            })?),
            None => None,
        };

        let db_path = config.db_path()?;
        let store = tokio::task::spawn_blocking(move || Store::open(&db_path)).await??;

        let socket_path = config.socket_path()?;
        let unix = bind_unix(&socket_path).await?;

        let tcp = match (config.listen, token) {
            (Some(addr), Some(token)) => {
                let listener = TcpListener::bind(addr)
                    .await
                    .with_context(|| format!("listen on {addr}"))?;
                Some((listener, Arc::from(token)))
            }
            _ => None,
        };

        Ok(Self {
            store: Arc::new(store),
            socket_path,
            unix,
            tcp,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp
            .as_ref()
            .and_then(|(listener, _)| listener.local_addr().ok())
    }

    /// Serves until `shutdown` completes, then ends the event streams, lets requests finish
    /// and removes the socket.
    pub async fn run(self, shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
        let (stop, stopped) = watch::channel(false);
        let app = http::router(http::AppState {
            store: self.store,
            shutdown: stopped.clone(),
        });
        tokio::spawn(async move {
            shutdown.await;
            stop.send_replace(true);
        });

        let unix =
            axum::serve(self.unix, app.clone()).with_graceful_shutdown(stopping(stopped.clone()));
        let tcp = async {
            match self.tcp {
                Some((listener, token)) => {
                    axum::serve(listener, http::require_token(app, token))
                        .with_graceful_shutdown(stopping(stopped))
                        .await
                }
                None => Ok(()),
            }
        };
        let served = tokio::try_join!(async { unix.await }, tcp);
        let _ = std::fs::remove_file(&self.socket_path);
        served.context("serve")?;
        Ok(())
    }
}

async fn stopping(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

/// Binds the socket with mode 0600 from the start, in a 0700 folder when it creates one.
async fn bind_unix(path: &Path) -> Result<UnixListener> {
    if let Some(dir) = path.parent()
        && !dir.exists()
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
    }
    if path.exists() {
        if UnixStream::connect(path).await.is_ok() {
            bail!("another server is listening on {}", path.display());
        }
        std::fs::remove_file(path).with_context(|| format!("remove stale {}", path.display()))?;
    }
    // SAFETY: umask only changes the mode of files created while it is set; the previous mask
    // is restored right after.
    let previous = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(path);
    unsafe { libc::umask(previous) };
    let listener = bound.with_context(|| format!("listen on {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod {}", path.display()))?;
    Ok(listener)
}
