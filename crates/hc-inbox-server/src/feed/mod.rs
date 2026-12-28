//! Feeds: streams the server subscribes to, each item becoming a message with source
//! `feed:<name>`. A connection that ends or fails is retried with exponential backoff.

mod http;
mod item;
mod template;
mod websocket;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use rustls_platform_verifier::ConfigVerifierExt as _;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::Url;

use crate::config::{FeedConfig, Split, TitleLines, Transport};
use crate::linear::Linear;
use crate::store::{Store, StoreError};

/// Lines and SSE events longer than this are refused.
const MAX_ITEM: usize = 1 << 20;

/// How long connecting may take, up to the response headers or the websocket upgrade.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// How feeds reconnect and notice a dead websocket.
#[derive(Debug, Clone, Copy)]
pub struct FeedTiming {
    /// The first reconnect delay, doubled after each connection that saved no new message.
    pub backoff: Duration,
    pub max_backoff: Duration,
    /// How often an idle websocket is pinged.
    pub ping: Duration,
    /// A websocket silent for this long, pings unanswered, is reconnected.
    pub silence: Duration,
}

impl Default for FeedTiming {
    fn default() -> Self {
        Self {
            backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            ping: Duration::from_secs(30),
            silence: Duration::from_secs(75),
        }
    }
}

/// A feed ready to run: its secret read and its options checked.
#[derive(Debug, Clone)]
pub(crate) struct Feed {
    name: String,
    url: Url,
    kind: Kind,
    token: Option<String>,
    title: Option<String>,
    title_lines: TitleLines,
    body: Option<String>,
    templates: template::Templates,
    id: Option<String>,
}

#[derive(Debug, Clone)]
enum Kind {
    WebSocket { ack: bool },
    Sse,
    Ndjson { cursor: Option<String> },
    Raw { split: Split },
}

impl Feed {
    pub(crate) fn new(config: &FeedConfig) -> Result<Self> {
        config.check()?;
        let mut url = Url::parse(&config.url).with_context(|| format!("url {:?}", config.url))?;
        let kind = match config.transport {
            Transport::Websocket => {
                let scheme = match url.scheme() {
                    "http" | "ws" => "ws",
                    "https" | "wss" => "wss",
                    other => bail!("a websocket url can't be {other}://"),
                };
                url.set_scheme(scheme)
                    .map_err(|()| anyhow::anyhow!("cannot use {scheme}:// in {url}"))?;
                Kind::WebSocket {
                    ack: config.ack.unwrap_or(true),
                }
            }
            transport => {
                if !matches!(url.scheme(), "http" | "https") {
                    bail!("a {transport:?} url must be http:// or https://");
                }
                match transport {
                    Transport::Sse => Kind::Sse,
                    Transport::Ndjson => Kind::Ndjson {
                        cursor: config.cursor_pointer(),
                    },
                    _ => Kind::Raw {
                        split: config.split.unwrap_or_default(),
                    },
                }
            }
        };
        Ok(Self {
            name: config.name.clone(),
            url,
            kind,
            token: config.token(|name| std::env::var(name).ok())?,
            title: config.title.clone(),
            title_lines: config.title_lines.unwrap_or_default(),
            body: config.body.clone(),
            templates: template::Templates::new(config)?,
            id: config.id.clone(),
        })
    }

    fn source(&self) -> String {
        format!("feed:{}", self.name)
    }
}

/// One item as a transport received it, before it becomes a message.
#[derive(Debug, Default, PartialEq)]
struct Item {
    text: String,
    /// The id the transport gave it; otherwise the feed's `id` pointer is tried.
    id: Option<String>,
    /// The feed's checkpoint once this item is saved.
    checkpoint: Option<String>,
    labels: Vec<String>,
    channel: Option<String>,
    /// The hc-inbox-webhook sequence number to acknowledge once it is saved.
    ack: Option<u64>,
}

/// What a feed connects with: one HTTP client and one TLS configuration for all feeds.
#[derive(Clone)]
pub(crate) struct Net {
    http: reqwest::Client,
    tls: Arc<rustls::ClientConfig>,
}

impl Net {
    /// Both verify certificates with the platform's trust store.
    pub(crate) fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent(concat!("hc-inbox-server/", env!("CARGO_PKG_VERSION")))
            .build()
            .context("build the feeds' HTTP client")?;
        let tls = rustls::ClientConfig::with_platform_verifier()
            .context("build the feeds' TLS configuration")?;
        Ok(Self {
            http,
            tls: Arc::new(tls),
        })
    }
}

/// An open feed connection.
enum Connection {
    WebSocket(Box<websocket::Connection>),
    Http(Box<http::Connection>),
}

impl Connection {
    async fn open(
        feed: &Feed,
        net: &Net,
        checkpoint: Option<String>,
        timing: FeedTiming,
    ) -> Result<Self> {
        Ok(match feed.kind {
            Kind::WebSocket { ack } => Self::WebSocket(Box::new(
                websocket::Connection::open(feed, ack, net.tls.clone(), timing).await?,
            )),
            _ => Self::Http(Box::new(
                http::Connection::open(feed, &net.http, checkpoint).await?,
            )),
        })
    }

    /// The next item, or `None` when the feed closed the connection.
    async fn next(&mut self) -> Result<Option<Item>> {
        match self {
            Self::WebSocket(connection) => connection.next().await,
            Self::Http(connection) => connection.next().await,
        }
    }

    async fn saved(&mut self, item: &Item) -> Result<()> {
        match (self, item.ack) {
            (Self::WebSocket(connection), Some(seq)) => connection.ack(seq).await,
            _ => Ok(()),
        }
    }
}

/// Runs each feed until `stopped` turns true. The tasks hold the store, so the caller waits
/// for them before it can release the database.
pub(crate) fn spawn(
    feeds: Vec<Feed>,
    store: Arc<Store>,
    linear: Option<Arc<Linear>>,
    net: Net,
    timing: FeedTiming,
    stopped: watch::Receiver<bool>,
) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    for feed in feeds {
        tasks.spawn(run(
            feed,
            store.clone(),
            linear.clone(),
            net.clone(),
            timing,
            stopped.clone(),
        ));
    }
    tasks
}

async fn run(
    feed: Feed,
    store: Arc<Store>,
    linear: Option<Arc<Linear>>,
    net: Net,
    timing: FeedTiming,
    mut stopped: watch::Receiver<bool>,
) {
    let mut backoff = Backoff::new(timing.backoff, timing.max_backoff);
    loop {
        let started = Instant::now();
        let mut delivered = false;
        match session(
            &feed,
            &store,
            linear.as_deref(),
            &net,
            timing,
            &mut stopped,
            &mut delivered,
        )
        .await
        {
            Ok(Ended::Stopped) => return,
            Ok(Ended::Closed) => tracing::info!(feed = feed.name, "the feed closed the connection"),
            Err(err) => tracing::warn!(feed = feed.name, "{err:#}"),
        }
        if delivered || started.elapsed() >= timing.max_backoff {
            backoff.reset();
        }
        let delay = backoff.next_delay();
        tracing::debug!(feed = feed.name, ?delay, "reconnecting");
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = stopped.wait_for(|stop| *stop) => return,
        }
    }
}

enum Ended {
    Closed,
    Stopped,
}

/// One connection, from opening it until it ends. A stop is noticed only while waiting on
/// the feed, never while an item is being saved, so no store write outlives the task.
async fn session(
    feed: &Feed,
    store: &Arc<Store>,
    linear: Option<&Linear>,
    net: &Net,
    timing: FeedTiming,
    stopped: &mut watch::Receiver<bool>,
    delivered: &mut bool,
) -> Result<Ended> {
    let checkpoint = blocking(store, {
        let name = feed.name.clone();
        move |store| store.feed_checkpoint(&name)
    })
    .await??;
    let open = tokio::time::timeout(
        OPEN_TIMEOUT,
        Connection::open(feed, net, checkpoint, timing),
    );
    let mut connection = tokio::select! {
        connection = open => connection.map_err(|_| anyhow::anyhow!("no answer in {OPEN_TIMEOUT:?}"))??,
        _ = stopped.wait_for(|stop| *stop) => return Ok(Ended::Stopped),
    };
    tracing::info!(feed = feed.name, url = %feed.url, "connected");
    loop {
        let item = tokio::select! {
            item = connection.next() => item?,
            _ = stopped.wait_for(|stop| *stop) => return Ok(Ended::Stopped),
        };
        let Some(item) = item else {
            return Ok(Ended::Closed);
        };
        if let Some(linear) = linear.filter(|l| l.matches_item(&feed.name, item.channel.as_deref()))
        {
            let seen = blocking(store, {
                let name = feed.name.clone();
                let id = item.id.clone();
                move |store| store.is_feed_item_seen(&name, id.as_deref())
            })
            .await??;
            if !seen {
                linear.handle_webhook(&item.text).await?;
                *delivered = true;
            }
            blocking(store, {
                let name = feed.name.clone();
                let id = item.id.clone();
                let checkpoint = item.checkpoint.clone();
                move |store| {
                    store.record_feed_item_seen(&name, id.as_deref(), checkpoint.as_deref())
                }
            })
            .await??;
            tokio::select! {
                saved = connection.saved(&item) => saved?,
                _ = stopped.wait_for(|stop| *stop) => return Ok(Ended::Stopped),
            }
            continue;
        }
        let (request, pointer_id) = item::publish_request(feed, &item);
        let id = item.id.clone().or(pointer_id);
        let saved = save(store, feed, &item, id.clone(), request).await?;
        let saved = match saved {
            Err(StoreError::Invalid(reason)) => {
                tracing::warn!(feed = feed.name, "saving the item as text: {reason}");
                let request = item::fallback_request(feed, &item);
                save(store, feed, &item, id, request).await?
            }
            saved => saved,
        };
        match saved? {
            Some(message) => {
                tracing::debug!(feed = feed.name, id = message.id, "saved");
                *delivered = true;
            }
            None => tracing::debug!(feed = feed.name, "dropped a replay"),
        }
        tokio::select! {
            saved = connection.saved(&item) => saved?,
            _ = stopped.wait_for(|stop| *stop) => return Ok(Ended::Stopped),
        }
    }
}

async fn save(
    store: &Arc<Store>,
    feed: &Feed,
    item: &Item,
    id: Option<String>,
    request: hc_inbox_proto::PublishRequest,
) -> Result<crate::store::Result<Option<hc_inbox_proto::Message>>> {
    let name = feed.name.clone();
    let checkpoint = item.checkpoint.clone();
    blocking(store, move |store| {
        store.publish_feed_item(&name, id.as_deref(), checkpoint.as_deref(), request)
    })
    .await
}

async fn blocking<T: Send + 'static>(
    store: &Arc<Store>,
    call: impl FnOnce(&Store) -> crate::store::Result<T> + Send + 'static,
) -> Result<crate::store::Result<T>> {
    let store = store.clone();
    Ok(tokio::task::spawn_blocking(move || call(&store)).await?)
}

#[derive(Debug)]
struct Backoff {
    initial: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            next: initial.min(max),
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay
    }

    fn reset(&mut self) {
        self.next = self.initial.min(self.max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_cap_and_resets() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(60));
        let delays: Vec<u64> = (0..8).map(|_| backoff.next_delay().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60]);
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    }

    fn feed(toml: &str) -> Result<Feed> {
        let config: FeedConfig = toml::from_str(toml).unwrap();
        Feed::new(&config)
    }

    #[test]
    fn a_websocket_feed_takes_an_http_url() {
        let feed = feed(
            r#"name = "hooks"
            url = "https://example.com/subscribe"
            transport = "websocket""#,
        )
        .unwrap();
        assert_eq!(feed.url.as_str(), "wss://example.com/subscribe");
        assert!(matches!(feed.kind, Kind::WebSocket { ack: true }));
        assert_eq!(feed.source(), "feed:hooks");
    }

    #[test]
    fn an_http_feed_refuses_a_websocket_url() {
        assert!(feed("name = \"f\"\nurl = \"ws://example.com\"\ntransport = \"sse\"").is_err());
        assert!(feed("name = \"f\"\nurl = \"not a url\"\ntransport = \"raw\"").is_err());
    }

    #[test]
    fn the_tls_configuration_builds_without_a_network() {
        Net::new().unwrap();
    }
}
