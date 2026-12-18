//! Websocket feeds. With `ack` the feed speaks the hc-inbox-webhook protocol: it greets with
//! `{"event":"open"}`, sends `{"event":"message","seq":n,"id":…,"channel":…,"message":…}`,
//! and deletes everything up to `n` when the server answers `{"ack":n}` after saving. Text
//! `ping` is answered `pong`. Without `ack`, each text frame is an item.

use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::{Instant, Interval, MissedTickBehavior};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use super::{Feed, FeedTiming, Item, MAX_ITEM};

pub(super) struct Connection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    ack: bool,
    ping: Interval,
    silence: std::time::Duration,
    heard: Instant,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum Frame {
    Open,
    Message {
        seq: u64,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        channel: Option<String>,
        message: Value,
    },
    #[serde(other)]
    Other,
}

impl Connection {
    pub(super) async fn open(
        feed: &Feed,
        ack: bool,
        tls: Arc<rustls::ClientConfig>,
        timing: FeedTiming,
    ) -> Result<Self> {
        let mut request = feed.url.as_str().into_client_request()?;
        if let Some(token) = &feed.token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .context("the token is not a valid header value")?;
            value.set_sensitive(true);
            request.headers_mut().insert(AUTHORIZATION, value);
        }
        let config = tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_ITEM * 2))
            .max_frame_size(Some(MAX_ITEM * 2));
        let (socket, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(config),
            false,
            Some(Connector::Rustls(tls)),
        )
        .await
        .map_err(describe)?;
        let mut ping = tokio::time::interval_at(Instant::now() + timing.ping, timing.ping);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Self {
            socket,
            ack,
            ping,
            silence: timing.silence,
            heard: Instant::now(),
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<Item>> {
        loop {
            let message = tokio::select! {
                message = self.socket.next() => message,
                _ = self.ping.tick() => {
                    let ping = if self.ack {
                        Message::text("ping")
                    } else {
                        Message::Ping(Default::default())
                    };
                    self.socket.send(ping).await?;
                    continue;
                }
                _ = tokio::time::sleep_until(self.heard + self.silence) => {
                    bail!("no answer for {:?}", self.silence);
                }
            };
            let Some(message) = message else {
                return Ok(None);
            };
            self.heard = Instant::now();
            let text = match message? {
                Message::Text(text) => text.as_str().to_string(),
                Message::Binary(bytes) if !self.ack => String::from_utf8_lossy(&bytes).into_owned(),
                Message::Close(_) => return Ok(None),
                _ => continue,
            };
            if !self.ack {
                return Ok(Some(Item {
                    text,
                    ..Default::default()
                }));
            }
            if text == "pong" {
                continue;
            }
            let frame = match serde_json::from_str::<Frame>(&text) {
                Ok(frame) => frame,
                Err(err) => match seq_of(&text) {
                    // Undecodable for good: acknowledging it keeps it from blocking the rest.
                    Some(seq) => {
                        tracing::warn!("skipped frame {}: {err}", truncate(&text));
                        self.ack(seq).await?;
                        continue;
                    }
                    None => bail!("unexpected frame {:?}: {err}", truncate(&text)),
                },
            };
            match frame {
                Frame::Open => tracing::debug!("the webhook feed is open"),
                Frame::Message {
                    seq,
                    id,
                    channel,
                    message,
                } => {
                    let text = match message {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    return Ok(Some(Item {
                        text,
                        id: id.filter(|id| !id.is_empty()),
                        checkpoint: Some(seq.to_string()),
                        labels: channel.into_iter().filter(|c| !c.is_empty()).collect(),
                        ack: Some(seq),
                    }));
                }
                Frame::Other => tracing::debug!("skipped frame {}", truncate(&text)),
            }
        }
    }

    pub(super) async fn ack(&mut self, seq: u64) -> Result<()> {
        let ack = serde_json::json!({ "ack": seq }).to_string();
        self.socket.send(Message::text(ack)).await?;
        Ok(())
    }
}

fn seq_of(text: &str) -> Option<u64> {
    let frame: Value = serde_json::from_str(text).ok()?;
    (frame["event"] == "message").then(|| frame["seq"].as_u64())?
}

/// A failed handshake's HTTP answer says why, where the error alone doesn't.
fn describe(err: tungstenite::Error) -> anyhow::Error {
    match err {
        tungstenite::Error::Http(response) => {
            let body = response
                .body()
                .as_deref()
                .map(String::from_utf8_lossy)
                .unwrap_or_default();
            anyhow::anyhow!("HTTP {}: {}", response.status(), truncate(body.trim()))
        }
        other => other.into(),
    }
}

fn truncate(text: &str) -> &str {
    match text.char_indices().nth(200) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}
