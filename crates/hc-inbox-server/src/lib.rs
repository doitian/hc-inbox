//! The hc-inbox server: owns the message database, serves the API on a local socket (a Unix
//! socket, or a named pipe on Windows) and, optionally, on TCP with a bearer token, and
//! subscribes to the configured feeds.

pub mod config;
mod deliver;
mod feed;
pub mod forward;
mod http;
pub mod linear;
pub mod notify;
#[cfg(windows)]
mod pipe;
pub mod purge;
pub mod store;

#[cfg(unix)]
use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
#[cfg(unix)]
use std::io::ErrorKind;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use anyhow::bail;
use anyhow::{Context as _, Result, anyhow};
use axum::Router;
use axum::serve::Listener;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;

pub use config::Config;
pub use deliver::{DeliveryTiming, signature};
pub use feed::FeedTiming;
pub use store::Store;

/// How long shutdown waits for open connections before closing them.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How often `/v1/events` sends an SSE keep-alive comment on the TCP listener.
pub const TCP_SSE_KEEP_ALIVE: Duration = Duration::from_secs(60);

#[cfg(unix)]
type LocalListener = UnixListener;
#[cfg(windows)]
type LocalListener = pipe::PipeListener;

/// A server with its database open, its socket path locked and its listeners bound.
pub struct Server {
    store: Arc<Store>,
    socket_path: PathBuf,
    #[cfg(unix)]
    socket_lock: File,
    local: LocalListener,
    tcp: Option<(TcpListener, Arc<str>)>,
    shutdown_grace: Duration,
    tcp_sse_keep_alive: Duration,
    feeds: Vec<feed::Feed>,
    net: Option<feed::Net>,
    feed_timing: FeedTiming,
    linear: Option<Arc<linear::Linear>>,
    deliverer: deliver::Deliverer,
    notifiers: Vec<Arc<notify::Notifier>>,
    notify_start: Option<notify::Start>,
    retention: purge::Retention,
}

impl Server {
    pub async fn bind(config: &Config) -> Result<Self> {
        let token = match config.listen {
            Some(_) => Some(config.token()?.ok_or_else(|| {
                anyhow!("listen is set but there is no token: set token_file, or the variable named by token_env (default HC_INBOX_TOKEN)")
            })?),
            None => None,
        };
        config.check_feeds()?;
        let feeds = config
            .feeds
            .iter()
            .map(|feed| feed::Feed::new(feed).with_context(|| format!("feed {:?}", feed.name)))
            .collect::<Result<Vec<_>>>()?;
        let net = (!feeds.is_empty()).then(feed::Net::new).transpose()?;
        let rules = forward::rules(&config.forwards)?;
        let deliverer = deliver::Deliverer::new(config)?;
        let notifiers = notify::notifiers(&config.notifies, deliverer.http())?;

        let db_path = config.db_path()?;
        let mut store = tokio::task::spawn_blocking(move || Store::open(&db_path)).await??;
        store.set_rules(rules);
        let store = Arc::new(store);
        let linear = match &config.linear {
            Some(linear_cfg) => Some(Arc::new(linear::Linear::new(
                linear_cfg,
                &config.feeds,
                deliverer.http().clone(),
                config.hc_program()?,
                store.clone(),
            )?)),
            None => None,
        };
        let notify_start = if notifiers.is_empty() {
            None
        } else {
            let (notifiers, timing, store) =
                (notifiers.clone(), config.notify_timing(), store.clone());
            Some(
                tokio::task::spawn_blocking(move || notify::start(&notifiers, timing, &store))
                    .await??,
            )
        };

        let socket_path = config.socket_path()?;
        #[cfg(unix)]
        let (local, socket_lock) = bind_unix(&socket_path).await?;
        #[cfg(windows)]
        let local = pipe::PipeListener::bind(&socket_path)?;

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
            store,
            socket_path,
            #[cfg(unix)]
            socket_lock,
            local,
            tcp,
            shutdown_grace: SHUTDOWN_GRACE,
            tcp_sse_keep_alive: TCP_SSE_KEEP_ALIVE,
            feeds,
            net,
            feed_timing: FeedTiming::default(),
            linear,
            deliverer,
            notifiers,
            notify_start,
            retention: config.retention(),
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

    pub fn set_shutdown_grace(&mut self, grace: Duration) {
        self.shutdown_grace = grace;
    }

    pub fn set_tcp_sse_keep_alive(&mut self, interval: Duration) {
        self.tcp_sse_keep_alive = interval;
    }

    pub fn set_feed_timing(&mut self, timing: FeedTiming) {
        self.feed_timing = timing;
    }

    pub fn set_delivery_timing(&mut self, timing: DeliveryTiming) {
        self.deliverer.set_timing(timing);
    }

    /// Serves, runs the feeds, delivers, notifies and purges until `shutdown` completes. Then it stops accepting,
    /// ends the event streams, the feeds and the deliveries, gives open connections the shutdown grace to finish,
    /// closes the rest, and removes the socket before releasing its lock (a named pipe goes away
    /// with its last handle).
    pub async fn run(self, shutdown: impl Future<Output = ()> + Send + 'static) -> Result<()> {
        let (stop, stopped) = watch::channel(false);
        let mut feeds = match self.net {
            Some(net) => feed::spawn(
                self.feeds,
                self.store.clone(),
                self.linear.clone(),
                net,
                self.feed_timing,
                stopped.clone(),
            ),
            None => JoinSet::new(),
        };
        let deliveries = tokio::spawn(deliver::run_queue(
            Arc::new(self.deliverer),
            self.store.clone(),
            stopped.clone(),
        ));
        let notifications = self.notify_start.map(|start| {
            tokio::spawn(notify::run(
                self.notifiers,
                start,
                self.store.clone(),
                stopped.clone(),
            ))
        });
        let purges = tokio::spawn(purge::run(
            self.store.clone(),
            self.retention,
            stopped.clone(),
        ));
        let local_app = http::router(http::AppState {
            store: self.store.clone(),
            linear: self.linear.clone(),
            shutdown: stopped.clone(),
            sse_keep_alive: None,
        });
        let tcp_server = self.tcp.map(|(listener, token)| {
            let app = http::require_token(
                http::router(http::AppState {
                    store: self.store,
                    linear: self.linear,
                    shutdown: stopped.clone(),
                    sse_keep_alive: Some(self.tcp_sse_keep_alive),
                }),
                token,
            );
            (listener, app)
        });
        tokio::spawn(async move {
            shutdown.await;
            stop.send_replace(true);
        });

        let grace = self.shutdown_grace;
        let tcp = async {
            if let Some((listener, app)) = tcp_server {
                serve(listener, app, stopped.clone(), grace).await;
            }
        };
        tokio::join!(serve(self.local, local_app, stopped.clone(), grace), tcp);
        while feeds.join_next().await.is_some() {}
        if let Err(err) = deliveries.await {
            tracing::error!("deliveries: {err}");
        }
        if let Err(err) = purges.await {
            tracing::error!("purges: {err}");
        }
        if let Some(notifications) = notifications
            && let Err(err) = notifications.await
        {
            tracing::error!("notifications: {err}");
        }

        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&self.socket_path);
            drop(self.socket_lock);
        }
        Ok(())
    }
}

/// Serves connections until `stopped` turns true, then drains them for at most `grace` and
/// aborts whatever is left, so a client that stops reading can't hold up shutdown.
async fn serve<L: Listener>(
    mut listener: L,
    app: Router,
    stopped: watch::Receiver<bool>,
    grace: Duration,
) {
    let graceful = GracefulShutdown::new();
    let mut connections = JoinSet::new();
    let stop = stopping(stopped);
    tokio::pin!(stop);
    loop {
        tokio::select! {
            (io, _) = listener.accept() => {
                let connection = http1::Builder::new()
                    .serve_connection(TokioIo::new(io), TowerToHyperService::new(app.clone()));
                let connection = graceful.watch(connection);
                connections.spawn(async move {
                    if let Err(err) = connection.await {
                        tracing::debug!("connection: {err}");
                    }
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = &mut stop => break,
        }
    }
    drop(listener);
    if tokio::time::timeout(grace, graceful.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("closing connections still open after {grace:?}");
    }
    connections.shutdown().await;
}

async fn stopping(mut stopped: watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

/// Locks `<socket>.lock` for the server's lifetime, so only one server owns the socket path
/// whatever database it uses. With the lock held, a socket file that refuses connections is
/// stale and is replaced. The new socket is bound in a fresh private folder, made 0600 and
/// only then moved into place, so it is never reachable with wider permissions.
#[cfg(unix)]
async fn bind_unix(path: &Path) -> Result<(UnixListener, File)> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    create_private_dir(dir)?;

    let lock_path = PathBuf::from(format!("{}.lock", path.display()));
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            bail!("another server owns {}", path.display())
        }
        Err(TryLockError::Error(err)) => {
            return Err(err).with_context(|| format!("lock {}", lock_path.display()));
        }
    }

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_socket() => {
            bail!("{} exists and is not a socket", path.display());
        }
        Ok(_) => match UnixStream::connect(path).await {
            Ok(_) => bail!("another server is listening on {}", path.display()),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::NotFound
                ) =>
            {
                match std::fs::remove_file(path) {
                    Err(err) if err.kind() != ErrorKind::NotFound => {
                        return Err(err)
                            .with_context(|| format!("remove stale {}", path.display()));
                    }
                    _ => {}
                }
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("cannot tell whether {} is in use", path.display()));
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("inspect {}", path.display())),
    }

    let scratch = tempfile::Builder::new()
        .prefix(".s")
        .rand_bytes(6)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(dir)
        .with_context(|| format!("create a scratch folder in {}", dir.display()))?;
    let temporary = scratch.path().join("s");
    let listener = UnixListener::bind(&temporary)
        .and_then(|listener| {
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&temporary, path)?;
            Ok(listener)
        })
        .with_context(|| format!("listen on {}", path.display()))?;
    Ok((listener, lock))
}

/// The event a server on Windows waits on to shut down, which `service stop` sets: Windows has
/// no signal to ask a process in another console to stop.
#[cfg(windows)]
pub fn stop_event_name(pid: u32) -> String {
    format!(r"Local\hc-inbox-server-stop-{pid}")
}

/// Completes once another process of this user sets this server's [`stop_event_name`] event.
#[cfg(windows)]
pub fn stop_requested() -> Result<impl Future<Output = ()> + Send + 'static> {
    use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};

    let name: Vec<u16> = stop_event_name(std::process::id())
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: the name is NUL-terminated; the event stays open for the process's lifetime.
    let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if event.is_null() {
        return Err(std::io::Error::last_os_error()).context("create the stop event");
    }
    let event = event as usize;
    let (set, stopped) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        // SAFETY: the event is never closed, so the handle stays valid.
        unsafe { WaitForSingleObject(event as _, INFINITE) };
        let _ = set.send(());
    });
    Ok(async move {
        let _ = stopped.await;
    })
}

/// Creates the missing folders of `dir` as 0700; existing ones keep their mode. On Windows they
/// inherit the parent's access list, which in the user's profile is private to the user.
pub fn create_private_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
    }
    Ok(())
}
