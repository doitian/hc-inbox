//! Websocket feeds. With `ack` the feed speaks the hc-inbox-webhook protocol: it greets with
//! `{"event":"open"}`, sends `{"event":"message","seq":n,"id":…,"channel":…,"message":…}`,
//! and deletes everything up to `n` when the server answers `{"ack":n}` after saving. Text
//! `ping` is answered `pong`. Without `ack`, each text frame is an item.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream};

use super::{Feed, FeedTiming, Item};

/// The largest body hc-inbox-webhook accepts.
const WEBHOOK_BODY: usize = 512 << 10;

/// A frame carries the body as a JSON string, where each byte can take up to six (`\u001f`),
/// plus the rest of the envelope.
const MAX_FRAME: usize = WEBHOOK_BODY * 6 + (64 << 10);

pub(super) struct Connection {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    ack: bool,
    ping_interval: Duration,
    silence: Duration,
    heard: Instant,
    timer: Pin<Box<Sleep>>,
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
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        let (socket, _) = tokio_tungstenite::connect_async_tls_with_config(
            request,
            Some(config),
            false,
            Some(Connector::Rustls(tls)),
        )
        .await
        .map_err(describe)?;
        let now = Instant::now();
        let timer = Box::pin(tokio::time::sleep_until(
            now + timing.ping.min(timing.silence),
        ));
        Ok(Self {
            socket,
            ack,
            ping_interval: timing.ping,
            silence: timing.silence,
            heard: now,
            timer,
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<Item>> {
        loop {
            let message = tokio::select! {
                biased;
                message = self.socket.next() => message,
                _ = &mut self.timer => {
                    let now = Instant::now();
                    let silence_at = self.heard + self.silence;
                    if now >= silence_at {
                        bail!("no answer for {:?}", self.silence);
                    }
                    let ping = if self.ack {
                        Message::text("ping")
                    } else {
                        Message::Ping(Default::default())
                    };
                    self.socket.send(ping).await?;
                    let next_ping = Instant::now() + self.ping_interval;
                    self.timer.as_mut().reset(next_ping.min(silence_at));
                    continue;
                }
            };
            let Some(message) = message else {
                return Ok(None);
            };
            let message = message?;
            let now = Instant::now();
            self.heard = now;
            self.timer
                .as_mut()
                .reset(now + self.ping_interval.min(self.silence));
            let text = match message {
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
                // The whole frame becomes the item, so it is still saved before its
                // acknowledgement and can't block the frames behind it.
                Err(err) => match whole_frame(&text) {
                    Some(item) => {
                        tracing::warn!("saving undecodable frame {} whole: {err}", truncate(&text));
                        return Ok(Some(item));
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
                    let channel = channel.filter(|c| !c.is_empty());
                    return Ok(Some(Item {
                        text,
                        id: id.filter(|id| !id.is_empty()),
                        checkpoint: Some(seq.to_string()),
                        labels: channel.iter().cloned().collect(),
                        channel,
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

/// A `message` frame that doesn't decode, as an item of its own text, when its `seq` can be
/// read to acknowledge it.
fn whole_frame(text: &str) -> Option<Item> {
    let frame: Value = serde_json::from_str(text).ok()?;
    if frame["event"] != "message" {
        return None;
    }
    let seq = frame["seq"].as_u64()?;
    let string = |key: &str| {
        frame[key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let channel = string("channel");
    Some(Item {
        text: text.to_string(),
        id: string("id"),
        checkpoint: Some(seq.to_string()),
        labels: channel.iter().cloned().collect(),
        channel,
        ack: Some(seq),
    })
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
