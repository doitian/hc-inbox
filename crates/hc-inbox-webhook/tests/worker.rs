//! Tests against a running worker: `wrangler dev --env-file tests/test.env`, at the URL in
//! `HC_INBOX_WEBHOOK_URL`. `scripts/e2e.sh` starts one and runs them. Without the variable they
//! pass without checking anything, so CI sets `HC_INBOX_WEBHOOK_REQUIRED` to make that fail.
//!
//! Every test shares the worker's one queue, so they take turns and start by draining it.

#![cfg(not(target_arch = "wasm32"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use hc_inbox_proto::{Client, Endpoint, ListQuery, Message};
use hc_inbox_server::config::FeedConfig;
use hc_inbox_server::{Config, FeedTiming, Server};
use hc_inbox_webhook::channel::{sign, sign_linear};
use hc_inbox_webhook::protocol::{MAX_BODY, WINDOW_ITEMS};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, MutexGuard, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Message as Frame};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const SUBSCRIBE_TOKEN: &str = "test-subscribe-token";
const CI_TOKEN: &str = "test-ci-token";
const FORGE_TOKEN: &str = "test-forge-token";
const DEPLOY_KEY: &str = "test-deploy-key";
const LINEAR_WEBHOOK_SIGNING_KEY: &str = "test-linear-secret";

/// How long a subscriber waits before deciding nothing more is coming.
const QUIET: Duration = Duration::from_millis(400);

/// How long a subscriber waits for a frame it expects.
const EXPECT: Duration = Duration::from_secs(15);

static TURN: Mutex<()> = Mutex::const_new(());

/// The worker's URL and this test's turn, or `None` to skip.
async fn worker() -> Option<(String, MutexGuard<'static, ()>)> {
    let Ok(url) = std::env::var("HC_INBOX_WEBHOOK_URL") else {
        assert!(
            std::env::var_os("HC_INBOX_WEBHOOK_REQUIRED").is_none(),
            "HC_INBOX_WEBHOOK_URL is not set"
        );
        eprintln!("skipped: HC_INBOX_WEBHOOK_URL is not set");
        return None;
    };
    let turn = TURN.lock().await;
    let url = url.trim_end_matches('/').to_string();
    drain(&url).await;
    Some((url, turn))
}

struct Subscriber {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl Subscriber {
    async fn connect(url: &str) -> Self {
        Self::try_connect(url, SUBSCRIBE_TOKEN).await.unwrap()
    }

    async fn try_connect(url: &str, token: &str) -> Result<Self, tungstenite::Error> {
        let mut request = format!("{}/subscribe", url.replacen("http", "ws", 1))
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_BODY * 6 + (64 << 10)))
            .max_frame_size(Some(MAX_BODY * 6 + (64 << 10)));
        let (socket, _) =
            tokio_tungstenite::connect_async_with_config(request, Some(config), false).await?;
        let mut subscriber = Self { socket };
        assert_eq!(subscriber.expect().await, json!({ "event": "open" }));
        Ok(subscriber)
    }

    /// The next text frame, or `None` after `wait`.
    async fn next_text(&mut self, wait: Duration) -> Option<String> {
        loop {
            let frame = timeout(wait, self.socket.next()).await.ok()??.unwrap();
            match frame {
                Frame::Text(text) => return Some(text.as_str().to_string()),
                Frame::Close(_) => return None,
                _ => continue,
            }
        }
    }

    async fn next(&mut self, wait: Duration) -> Option<Value> {
        let text = self.next_text(wait).await?;
        Some(serde_json::from_str(&text).unwrap_or_else(|_| panic!("a JSON frame: {text}")))
    }

    async fn expect(&mut self) -> Value {
        self.next(EXPECT).await.expect("a frame in time")
    }

    /// `count` message frames, and then nothing more.
    async fn messages(&mut self, count: usize) -> Vec<Value> {
        let mut frames = Vec::new();
        for _ in 0..count {
            let frame = self.expect().await;
            assert_eq!(frame["event"], "message", "{frame}");
            frames.push(frame);
        }
        if let Some(extra) = self.next(QUIET).await {
            panic!("more than {count} frames: {extra}");
        }
        frames
    }

    /// Every message frame until the worker goes quiet.
    async fn rest(&mut self) -> Vec<Value> {
        let mut frames = Vec::new();
        while let Some(frame) = self.next(QUIET).await {
            assert_eq!(frame["event"], "message", "{frame}");
            frames.push(frame);
        }
        frames
    }

    async fn send(&mut self, text: &str) {
        self.socket.send(Frame::text(text)).await.unwrap();
    }

    async fn ack(&mut self, seq: u64) {
        self.send(&json!({ "ack": seq }).to_string()).await;
    }

    async fn close(mut self) {
        let _ = self.socket.close(None).await;
    }
}

fn seqs(frames: &[Value]) -> Vec<u64> {
    frames.iter().map(|f| f["seq"].as_u64().unwrap()).collect()
}

/// Acknowledges everything earlier tests left behind.
async fn drain(url: &str) {
    loop {
        let mut subscriber = Subscriber::connect(url).await;
        let Some(&last) = seqs(&subscriber.rest().await).last() else {
            subscriber.close().await;
            return;
        };
        subscriber.ack(last).await;
        sleep(QUIET).await;
        subscriber.close().await;
    }
}

/// The `count` message frames a fresh subscriber is replayed.
async fn replayed(url: &str, count: usize) -> Vec<Value> {
    let mut subscriber = Subscriber::connect(url).await;
    let frames = subscriber.messages(count).await;
    subscriber.close().await;
    frames
}

/// Polls until a fresh subscriber is replayed the items with these ids, after acks that take
/// effect a moment after they are sent.
async fn until_replayed(url: &str, ids: &[&str]) {
    let deadline = Instant::now() + EXPECT;
    loop {
        let mut subscriber = Subscriber::connect(url).await;
        let frames = subscriber.rest().await;
        subscriber.close().await;
        let got: Vec<_> = frames.iter().map(|f| f["id"].as_str().unwrap()).collect();
        if got == ids {
            return;
        }
        assert!(Instant::now() < deadline, "replayed {got:?}, not {ids:?}");
    }
}

async fn post(url: &str, channel: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .post(format!("{url}/hook/{channel}"))
        .body(body.to_vec());
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

/// Posts `chunks` with chunked transfer encoding: no `Content-Length`.
async fn post_chunked(
    url: &str,
    channel: &str,
    headers: &[(&str, &str)],
    chunks: Vec<Vec<u8>>,
) -> (u16, String) {
    let stream = futures_util::stream::iter(chunks.into_iter().map(Ok::<_, std::io::Error>));
    let mut request = reqwest::Client::new()
        .post(format!("{url}/hook/{channel}"))
        .body(reqwest::Body::wrap_stream(stream));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

async fn post_ci(url: &str, body: &str) -> String {
    let (status, text) = post(
        url,
        "ci",
        &[("Authorization", &format!("Bearer {CI_TOKEN}"))],
        body.as_bytes(),
    )
    .await;
    assert_eq!(status, 202, "{text}");
    serde_json::from_str::<Value>(&text).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn post_signed(url: &str, time: i64, signature: &str, body: &[u8]) -> (u16, String) {
    post(
        url,
        "deploys",
        &[
            ("X-Webhook-Timestamp", &time.to_string()),
            ("X-Webhook-Signature", signature),
        ],
        body,
    )
    .await
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[tokio::test]
async fn bearer_channels_check_their_token() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let bearer = format!("Bearer {CI_TOKEN}");
    type Headers<'a> = &'a [(&'a str, &'a str)];
    let cases: &[(&str, Headers, u16)] = &[
        ("ci", &[("Authorization", &bearer)], 202),
        ("ci", &[("Authorization", "Bearer wrong")], 401),
        ("ci", &[("Authorization", CI_TOKEN)], 401),
        ("ci", &[], 401),
        ("ci", &[("X-Forge-Token", FORGE_TOKEN)], 401),
        ("forge", &[("X-Forge-Token", FORGE_TOKEN)], 202),
        ("forge", &[("Authorization", &bearer)], 401),
        ("nope", &[("Authorization", &bearer)], 404),
        ("unset", &[("Authorization", "Bearer ")], 500),
    ];
    for (channel, headers, status) in cases {
        let (got, text) = post(&url, channel, headers, b"{}").await;
        assert_eq!(got, *status, "{channel} {headers:?}: {text}");
    }
    let response = reqwest::get(format!("{url}/hook/ci")).await.unwrap();
    assert_eq!(response.status().as_u16(), 405);
    let response = reqwest::get(format!("{url}/other")).await.unwrap();
    assert_eq!(response.status().as_u16(), 404);

    let frames = replayed(&url, 2).await;
    let channels: Vec<_> = frames.iter().map(|f| f["channel"].clone()).collect();
    assert_eq!(channels, ["ci", "forge"]);
}

#[tokio::test]
async fn hmac_channels_check_signature_and_clock_skew() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let body = br#"{"deploy":"failed"}"#;
    let signed = |time: i64| sign(DEPLOY_KEY, &time.to_string(), body);
    let now = now();
    assert_eq!(post_signed(&url, now, &signed(now), body).await.0, 202);
    let prefixed = format!("v1={}", signed(now - 60));
    assert_eq!(post_signed(&url, now - 60, &prefixed, body).await.0, 202);

    let refused = [
        (now, sign("wrong key", &now.to_string(), body)),
        (now, signed(now - 1)),
        (now - 400, signed(now - 400)),
        (now + 400, signed(now + 400)),
        (now, "not hex".to_string()),
    ];
    for (time, signature) in refused {
        let (status, text) = post_signed(&url, time, &signature, body).await;
        assert_eq!(status, 401, "{time} {signature}: {text}");
    }
    let (status, _) = post(
        &url,
        "deploys",
        &[("X-Webhook-Signature", &signed(now))],
        body,
    )
    .await;
    assert_eq!(status, 401);

    let frames = replayed(&url, 2).await;
    assert!(frames.iter().all(|f| f["channel"] == "deploys"));
    assert!(
        frames
            .iter()
            .all(|f| f["message"] == r#"{"deploy":"failed"}"#)
    );
}

#[tokio::test]
async fn linear_channels_check_body_signature_and_webhook_timestamp() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let now_ms = now() * 1000;
    let body = json!({
        "action": "update",
        "type": "Issue",
        "webhookTimestamp": now_ms,
        "data": { "id": "issue-1" }
    })
    .to_string();
    let sig = sign_linear(LINEAR_WEBHOOK_SIGNING_KEY, body.as_bytes());
    let (status, text) = post(
        &url,
        "linear",
        &[("Linear-Signature", &sig)],
        body.as_bytes(),
    )
    .await;
    assert_eq!(status, 202, "{text}");

    let stale = json!({
        "action": "update",
        "type": "Issue",
        "webhookTimestamp": now_ms - 400_000,
    })
    .to_string();
    let stale_sig = sign_linear(LINEAR_WEBHOOK_SIGNING_KEY, stale.as_bytes());
    assert_eq!(
        post(
            &url,
            "linear",
            &[("Linear-Signature", &stale_sig)],
            stale.as_bytes()
        )
        .await
        .0,
        401
    );
    assert_eq!(
        post(
            &url,
            "linear",
            &[("Linear-Signature", &sign_linear("wrong", body.as_bytes()))],
            body.as_bytes()
        )
        .await
        .0,
        401
    );

    let frames = replayed(&url, 1).await;
    assert_eq!(frames[0]["channel"], "linear");
    assert_eq!(frames[0]["message"], body);
}

#[tokio::test]
async fn utf8_bodies_up_to_512_kib_are_kept_whole() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let auth = format!("Bearer {CI_TOKEN}");
    let headers = [("Authorization", auth.as_str())];
    let (status, _) = post(&url, "ci", &headers, &vec![b'a'; MAX_BODY + 1]).await;
    assert_eq!(status, 413);
    let chunks = || vec![vec![b'a'; 64 << 10]; 8];
    let mut over = chunks();
    over.push(b"a".to_vec());
    let (status, text) = post_chunked(&url, "ci", &headers, over).await;
    assert_eq!(status, 413, "{text}");
    let bad = [("Authorization", "Bearer wrong")];
    let (status, _) = post_chunked(&url, "ci", &bad, chunks()).await;
    assert_eq!(status, 401);
    let (status, text) = post_chunked(&url, "ci", &headers, chunks()).await;
    assert_eq!(status, 202, "{text}");
    let frames = replayed(&url, 1).await;
    assert_eq!(frames[0]["message"], "a".repeat(MAX_BODY));
    drain(&url).await;

    let escaped = vec![1u8; MAX_BODY];
    let (status, text) = post(&url, "ci", &headers, &escaped).await;
    assert_eq!(status, 202, "{text}");
    let invalid = [b"valid then ".as_slice(), &[0xff; 16]].concat();
    let (status, text) = post(&url, "ci", &headers, &invalid).await;
    assert_eq!(status, 415, "{text}");
    let (status, _) = post(&url, "ci", &[("Authorization", "Bearer wrong")], &invalid).await;
    assert_eq!(status, 401);
    let time = now();
    let signature = sign(DEPLOY_KEY, &time.to_string(), &invalid);
    assert_eq!(post_signed(&url, time, &signature, &invalid).await.0, 415);
    assert_eq!(post_signed(&url, time, "bad", &invalid).await.0, 401);
    let multibyte = "é✓🦀".repeat(1000);
    let (status, text) = post(&url, "ci", &headers, multibyte.as_bytes()).await;
    assert_eq!(status, 202, "{text}");
    let bom = "\u{feff}{\"a\":1}";
    let (status, text) = post(&url, "ci", &headers, bom.as_bytes()).await;
    assert_eq!(status, 202, "{text}");
    let time = now();
    let signature = sign(DEPLOY_KEY, &time.to_string(), bom.as_bytes());
    assert_eq!(
        post_signed(&url, time, &signature, bom.as_bytes()).await.0,
        202
    );

    let frames = replayed(&url, 4).await;
    assert_eq!(frames[0]["message"], "\u{1}".repeat(MAX_BODY));
    assert_eq!(frames[1]["message"], multibyte.as_str());
    assert_eq!(frames[2]["message"], bom);
    assert_eq!(frames[3]["message"], bom);
}

#[tokio::test]
async fn subscribers_get_unacknowledged_items_until_acknowledged() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let ids = [
        post_ci(&url, r#"{"n":1}"#).await,
        post_ci(&url, "two").await,
        post_ci(&url, r#"{"n":3}"#).await,
    ];

    let mut subscriber = Subscriber::connect(&url).await;
    let frames = subscriber.messages(3).await;
    let got_ids: Vec<_> = frames.iter().map(|f| f["id"].as_str().unwrap()).collect();
    assert_eq!(got_ids, ids);
    let seq = seqs(&frames);
    assert!(seq.windows(2).all(|w| w[0] < w[1]), "{seq:?}");
    assert_eq!(frames[1]["message"], "two");
    assert!(frames[0]["time"].as_i64().unwrap() >= now() - 60);

    subscriber.send("ping").await;
    assert_eq!(subscriber.next_text(EXPECT).await.as_deref(), Some("pong"));

    let live = post_ci(&url, "live").await;
    let frame = subscriber.expect().await;
    assert_eq!(frame["id"], live.as_str());
    assert_eq!(frame["message"], "live");

    subscriber.ack(seq[1]).await;
    subscriber.send("not an ack").await;
    subscriber.send(r#"{"ack":"3"}"#).await;
    subscriber.close().await;
    until_replayed(&url, &[&ids[2], &live]).await;
}

#[tokio::test]
async fn a_backlog_is_replayed_in_windows_as_acks_arrive() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let mut ids = Vec::new();
    for n in 0..WINDOW_ITEMS * 2 + 5 {
        ids.push(post_ci(&url, &n.to_string()).await);
    }

    let mut subscriber = Subscriber::connect(&url).await;
    let mut frames = subscriber.messages(WINDOW_ITEMS).await;
    let live = post_ci(&url, "live").await;
    assert_eq!(subscriber.next(QUIET).await, None, "the window is full");

    subscriber.ack(seqs(&frames)[9]).await;
    frames.extend(subscriber.messages(10).await);
    subscriber.ack(*seqs(&frames).last().unwrap()).await;
    ids.push(live);
    frames.extend(subscriber.messages(ids.len() - frames.len()).await);
    let got: Vec<_> = frames.iter().map(|f| f["id"].as_str().unwrap()).collect();
    assert_eq!(got, ids);
    let seq = seqs(&frames);
    assert!(seq.windows(2).all(|w| w[0] < w[1]), "{seq:?}");

    subscriber.ack(u64::MAX).await;
    subscriber.close().await;
    until_replayed(&url, &[]).await;
}

#[tokio::test]
async fn large_items_share_a_byte_window() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    for _ in 0..6 {
        post_ci(&url, &"b".repeat(MAX_BODY)).await;
    }
    let mut subscriber = Subscriber::connect(&url).await;
    let frames = subscriber.messages(4).await;
    subscriber.ack(seqs(&frames)[1]).await;
    let more = subscriber.messages(2).await;
    assert_eq!(seqs(&more)[0], seqs(&frames)[3] + 1);
    subscriber.close().await;
}

#[tokio::test]
async fn an_ack_covers_only_what_was_sent() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    for n in 0..=WINDOW_ITEMS {
        post_ci(&url, &n.to_string()).await;
    }
    let mut subscriber = Subscriber::connect(&url).await;
    let frames = subscriber.messages(WINDOW_ITEMS).await;
    subscriber.ack(u64::MAX).await;
    let unsent = subscriber.messages(1).await;
    assert_eq!(seqs(&unsent)[0], seqs(&frames).last().unwrap() + 1);
    subscriber.close().await;
    until_replayed(&url, &[unsent[0]["id"].as_str().unwrap()]).await;
}

#[tokio::test]
async fn subscribing_needs_the_token_and_a_websocket() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    match Subscriber::try_connect(&url, "wrong").await {
        Err(tungstenite::Error::Http(response)) => assert_eq!(response.status(), 401),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("subscribed with a wrong token"),
    }
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{url}/subscribe"))
        .bearer_auth(SUBSCRIBE_TOKEN)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 426);
    let response = client.get(format!("{url}/subscribe")).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
}

/// `s.sock` in `dir`, or on Windows a pipe named after it.
fn socket_in(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_str().unwrap();
        PathBuf::from(format!(r"\\.\pipe\hc-inbox-test-{name}"))
    } else {
        dir.join("s.sock")
    }
}

struct Inbox {
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Inbox {
    async fn start(dir: &tempfile::TempDir, url: &str) -> Self {
        let token_file = dir.path().join("subscribe-token");
        std::fs::write(&token_file, SUBSCRIBE_TOKEN).unwrap();
        let feed: FeedConfig = toml::from_str(&format!(
            "name = \"hooks\"\nurl = \"{url}/subscribe\"\ntransport = \"websocket\"\n\
             title = \"/title\"\ntoken_file = {:?}",
            token_file.display().to_string()
        ))
        .unwrap();
        let config = Config {
            socket: Some(socket_in(dir.path())),
            db: Some(dir.path().join("inbox.redb")),
            feeds: vec![feed],
            ..Default::default()
        };
        let mut server = Server::bind(&config).await.unwrap();
        server.set_shutdown_grace(Duration::from_millis(300));
        server.set_feed_timing(FeedTiming {
            backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(400),
            ping: Duration::from_millis(200),
            silence: Duration::from_secs(1),
        });
        let socket = server.socket_path().to_path_buf();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self { socket, stop, task }
    }

    async fn messages(&self) -> Vec<Message> {
        let mut messages = Client::new(Endpoint::Local(self.socket.clone()))
            .list(&ListQuery {
                source: Some("feed:hooks".into()),
                limit: Some(1000),
                ..Default::default()
            })
            .await
            .unwrap();
        messages.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        messages
    }

    async fn wait_for(&self, count: usize) -> Vec<Message> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let messages = self.messages().await;
            if messages.len() >= count {
                return messages;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {count}");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        timeout(Duration::from_secs(5), self.task)
            .await
            .expect("the server stops")
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn the_server_websocket_feed_saves_and_acknowledges_webhooks() {
    let Some((url, _turn)) = worker().await else {
        return;
    };
    let dir = tempfile::Builder::new().prefix("hcw").tempdir().unwrap();
    post_ci(
        &url,
        r#"{"title":"Deploy failed","n":18446744073709551617}"#,
    )
    .await;

    let inbox = Inbox::start(&dir, &url).await;
    let messages = inbox.wait_for(1).await;
    assert_eq!(messages[0].title, "Deploy failed");
    assert_eq!(messages[0].labels, ["ci"]);
    assert_eq!(
        messages[0].payload.as_ref().unwrap().get(),
        r#"{"title":"Deploy failed","n":18446744073709551617}"#
    );

    let time = now();
    let signature = sign(DEPLOY_KEY, &time.to_string(), b"plain text");
    assert_eq!(
        post_signed(&url, time, &signature, b"plain text").await.0,
        202
    );
    let messages = inbox.wait_for(2).await;
    assert_eq!(messages[1].title, "plain text");
    assert_eq!(messages[1].labels, ["deploys"]);
    inbox.stop().await;
    until_replayed(&url, &[]).await;

    let away: Vec<String> = (0..WINDOW_ITEMS * 2 + 3)
        .map(|n| format!("While the server was away {n}"))
        .collect();
    for title in &away {
        post_ci(&url, &json!({ "title": title }).to_string()).await;
    }
    let inbox = Inbox::start(&dir, &url).await;
    let count = 2 + away.len();
    let messages = inbox.wait_for(count).await;
    let titles: Vec<_> = messages[2..].iter().map(|m| m.title.clone()).collect();
    assert_eq!(titles, away);
    sleep(QUIET).await;
    assert_eq!(inbox.messages().await.len(), count);
    inbox.stop().await;
    until_replayed(&url, &[]).await;
}
