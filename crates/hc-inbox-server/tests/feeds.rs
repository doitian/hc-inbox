use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::stream;
use hc_inbox_proto::{Client, Endpoint, ListQuery, Message};
use hc_inbox_server::config::FeedConfig;
use hc_inbox_server::{Config, FeedTiming, Server};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const FEED_TOKEN: &str = "feed-token";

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
    dir: tempfile::TempDir,
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Inbox {
    async fn start(feed: &str) -> Self {
        let dir = tempfile::Builder::new().prefix("hcf").tempdir().unwrap();
        Self::start_in(dir, feed).await
    }

    /// `feed` is the body of one `[[feed]]` table; `token_file` is added to it.
    async fn start_in(dir: tempfile::TempDir, feed: &str) -> Self {
        let token_file = dir.path().join("feed-token");
        std::fs::write(&token_file, format!("{FEED_TOKEN}\n")).unwrap();
        let feed = format!(
            "{feed}\ntoken_file = {:?}",
            token_file.display().to_string()
        );
        let feed: FeedConfig = toml::from_str(&feed).unwrap();
        let config = Config {
            socket: Some(socket_in(dir.path())),
            db: Some(dir.path().join("inbox.redb")),
            feeds: vec![feed],
            hc: Some("/usr/bin/false".into()),
            hc_bot: Some("/usr/bin/false".into()),
            ..Default::default()
        };
        let mut server = Server::bind(&config).await.unwrap();
        server.set_shutdown_grace(Duration::from_millis(300));
        server.set_feed_timing(FeedTiming {
            backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(400),
            ping: Duration::from_millis(100),
            silence: Duration::from_secs(2),
        });
        let socket = server.socket_path().to_path_buf();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            dir,
            socket,
            stop,
            task,
        }
    }

    async fn messages(&self, feed: &str) -> Vec<Message> {
        let client = Client::new(Endpoint::Local(self.socket.clone()));
        let mut messages = client
            .list(&ListQuery {
                source: Some(format!("feed:{feed}")),
                ..Default::default()
            })
            .await
            .unwrap();
        messages.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        messages
    }

    async fn titles(&self, feed: &str) -> Vec<String> {
        self.messages(feed)
            .await
            .into_iter()
            .map(|message| message.title)
            .collect()
    }

    async fn wait_for_titles(&self, feed: &str, count: usize) -> Vec<String> {
        until(&format!("{count} messages from {feed}"), || async {
            self.titles(feed).await.len() >= count
        })
        .await;
        self.titles(feed).await
    }

    async fn stop(self) -> tempfile::TempDir {
        self.stop.send(()).unwrap();
        timeout(Duration::from_secs(5), self.task)
            .await
            .expect("the server stops with feeds connected")
            .unwrap()
            .unwrap();
        self.dir
    }
}

async fn until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        sleep(Duration::from_millis(20)).await;
    }
}

async fn serve_mock(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some(&format!("Bearer {FEED_TOKEN}"))
}

/// A webhook worker: keeps frames until they are acknowledged and replays them on connect.
#[derive(Default)]
struct Worker {
    unacked: Mutex<Vec<Value>>,
    acks: Mutex<Vec<u64>>,
    pings: AtomicUsize,
    connections: AtomicUsize,
    kick: Notify,
}

impl Worker {
    fn push(&self, seq: u64, id: &str, message: &str) {
        self.unacked.lock().unwrap().push(json!({
            "event": "message", "seq": seq, "id": id, "time": 0,
            "channel": "github", "message": message,
        }));
    }

    fn push_frame(&self, frame: Value) {
        self.unacked.lock().unwrap().push(frame);
    }

    fn unacked(&self) -> usize {
        self.unacked.lock().unwrap().len()
    }
}

async fn subscribe(
    State(worker): State<Arc<Worker>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, "wrong token").into_response();
    }
    upgrade.on_upgrade(move |socket| serve_worker(worker, socket))
}

async fn serve_worker(worker: Arc<Worker>, mut socket: WebSocket) {
    worker.connections.fetch_add(1, Ordering::SeqCst);
    let open = json!({ "event": "open", "time": 0 }).to_string();
    socket.send(WsMessage::text(open)).await.unwrap();
    let frames = worker.unacked.lock().unwrap().clone();
    for frame in frames {
        socket
            .send(WsMessage::text(frame.to_string()))
            .await
            .unwrap();
    }
    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(WsMessage::Text(text))) if text.as_str() == "ping" => {
                    worker.pings.fetch_add(1, Ordering::SeqCst);
                    let _ = socket.send(WsMessage::text("pong")).await;
                }
                Some(Ok(WsMessage::Text(text))) => {
                    let ack = serde_json::from_str::<Value>(text.as_str()).unwrap()["ack"]
                        .as_u64()
                        .unwrap();
                    worker
                        .unacked
                        .lock()
                        .unwrap()
                        .retain(|frame| frame["seq"].as_u64().unwrap() > ack);
                    worker.acks.lock().unwrap().push(ack);
                }
                Some(Ok(_)) => {}
                _ => return,
            },
            _ = worker.kick.notified() => return,
        }
    }
}

#[tokio::test]
async fn websocket_feed_acknowledges_saved_items_and_drops_replays() {
    let worker = Arc::new(Worker::default());
    worker.push(
        1,
        "a",
        r#"{"pr":{"title":"Deploy failed"},"n":18446744073709551617}"#,
    );
    worker.push(2, "b", "plain text body");
    let url = serve_mock(
        Router::new()
            .route("/subscribe", get(subscribe))
            .with_state(worker.clone()),
    )
    .await;
    let inbox = Inbox::start(&format!(
        "name = \"hooks\"\nurl = \"{url}/subscribe\"\ntransport = \"websocket\"\ntitle = \"/pr/title\""
    ))
    .await;

    let titles = inbox.wait_for_titles("hooks", 2).await;
    assert_eq!(titles, ["Deploy failed", "plain text body"]);
    until("both acknowledged", || async { worker.unacked() == 0 }).await;
    assert_eq!(*worker.acks.lock().unwrap(), [1, 2]);

    let messages = inbox.messages("hooks").await;
    assert_eq!(messages[0].labels, ["github"]);
    assert_eq!(
        messages[0].payload.as_ref().unwrap().get(),
        r#"{"pr":{"title":"Deploy failed"},"n":18446744073709551617}"#
    );
    assert_eq!(
        messages[1].payload.as_ref().unwrap().get(),
        r#""plain text body""#
    );

    worker.push(3, "a", r#"{"pr":{"title":"Deploy failed again"}}"#);
    worker.push(4, "c", r#"{"pr":{"title":"Next"}}"#);
    worker.kick.notify_one();
    until("the replay and the new item acknowledged", || async {
        worker.unacked() == 0
    })
    .await;
    assert!(worker.connections.load(Ordering::SeqCst) >= 2);
    assert_eq!(
        inbox.titles("hooks").await,
        ["Deploy failed", "plain text body", "Next"]
    );

    worker.push_frame(json!({ "event": "message", "seq": 5, "id": "d", "message": 7 }));
    worker.push_frame(json!({ "event": "message", "seq": 6, "id": "e" }));
    worker.push(7, "", "no id, first");
    worker.push(8, "", "no id, second");
    worker.kick.notify_one();
    until("the odd frames acknowledged", || async {
        worker.unacked() == 0
    })
    .await;
    assert_eq!(
        inbox.titles("hooks").await[3..],
        [
            "7",
            r#"{"event":"message","id":"e","seq":6}"#,
            "no id, first",
            "no id, second"
        ]
    );

    let largest = "\u{1}".repeat(512 << 10);
    worker.push(9, "largest", &largest);
    worker.kick.notify_one();
    until("the largest body acknowledged", || async {
        worker.unacked() == 0
    })
    .await;
    let messages = inbox.messages("hooks").await;
    assert_eq!(messages.last().unwrap().body, largest);

    until("a ping", || async {
        worker.pings.load(Ordering::SeqCst) > 0
    })
    .await;
    inbox.stop().await;
}

#[tokio::test]
async fn websocket_feed_without_ack_takes_each_text_frame() {
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let router = Router::new()
        .route(
            "/",
            get(
                |State(received): State<Arc<Mutex<Vec<String>>>>, upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(move |mut socket| async move {
                        for frame in [r#"{"id":"x1","msg":"one"}"#, r#"{"id":"x1","msg":"dup"}"#, "two"] {
                            socket.send(WsMessage::text(frame)).await.unwrap();
                        }
                        while let Some(Ok(message)) = socket.recv().await {
                            if let WsMessage::Text(text) = message {
                                received.lock().unwrap().push(text.to_string());
                            }
                        }
                    })
                },
            ),
        )
        .with_state(received.clone());
    let url = serve_mock(router).await;
    let inbox = Inbox::start(&format!(
        "name = \"plain\"\nurl = \"{url}/\"\ntransport = \"websocket\"\nack = false\ntitle = \"/msg\"\nid = \"/id\""
    ))
    .await;
    let titles = inbox.wait_for_titles("plain", 2).await;
    assert_eq!(titles, ["one", "two"]);
    sleep(Duration::from_millis(300)).await;
    assert!(received.lock().unwrap().is_empty());
    inbox.stop().await;
}

#[derive(Default)]
struct SseMock {
    last_event_ids: Mutex<Vec<Option<String>>>,
    clear: std::sync::atomic::AtomicBool,
}

async fn sse(State(mock): State<Arc<SseMock>>, headers: HeaderMap) -> Response {
    if !authorized(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let last = headers
        .get("last-event-id")
        .map(|value| value.to_str().unwrap().to_string());
    let earlier = {
        let mut ids = mock.last_event_ids.lock().unwrap();
        ids.push(last.clone());
        ids.iter().filter(|id| **id == last).count() - 1
    };
    let body = match (last.as_deref(), earlier) {
        (None, 0) => ": hello\n\nid: 1\ndata: {\"t\":\"one\"}\n\nid: 2\ndata: two\n\n",
        (Some("2"), 0) => "data: {\"t\":\"between\"}\n\n",
        (Some("2"), _) => "id: 2\ndata: two again\n\nid: 3\r\nevent: x\r\ndata: three\r\n\r\n",
        (Some("3"), _) if mock.clear.load(Ordering::SeqCst) => "id\ndata: cleared\n\n",
        _ => "",
    };
    ([("content-type", "text/event-stream")], body).into_response()
}

#[tokio::test]
async fn sse_feed_resumes_with_last_event_id_across_restarts() {
    let mock = Arc::new(SseMock::default());
    let url = serve_mock(
        Router::new()
            .route("/events", get(sse))
            .with_state(mock.clone()),
    )
    .await;
    let feed =
        format!("name = \"events\"\nurl = \"{url}/events\"\ntransport = \"sse\"\ntitle = \"/t\"");
    let ids = || mock.last_event_ids.lock().unwrap().clone();
    let inbox = Inbox::start(&feed).await;
    let titles = inbox.wait_for_titles("events", 4).await;
    assert_eq!(titles, ["one", "two", "between", "three"]);
    until("a request resuming after 3", || async {
        ids().contains(&Some("3".into()))
    })
    .await;
    let dir = inbox.stop().await;
    let id = |id: &str| Some(id.to_string());
    assert_eq!(ids()[..4], [None, id("2"), id("2"), id("3")]);

    let seen = ids().len();
    let inbox = Inbox::start_in(dir, &feed).await;
    until("a request after the restart", || async {
        ids().len() > seen
    })
    .await;
    assert_eq!(ids()[seen], id("3"));

    mock.clear.store(true, Ordering::SeqCst);
    inbox.wait_for_titles("events", 5).await;
    until("a request without an ID", || async {
        ids()[seen..].contains(&None)
    })
    .await;
    assert_eq!(inbox.titles("events").await[4], "cleared");
    inbox.stop().await;
}

#[derive(Default)]
struct NdjsonMock {
    afters: Mutex<Vec<String>>,
}

#[tokio::test]
async fn ndjson_feed_resumes_after_its_cursor_and_drops_replays() {
    let mock = Arc::new(NdjsonMock::default());
    let router = Router::new()
        .route(
            "/items",
            get(
                |State(mock): State<Arc<NdjsonMock>>, RawQuery(query): RawQuery| async move {
                    let query = query.unwrap_or_default();
                    let pairs: Vec<(String, String)> =
                        url::form_urlencoded::parse(query.as_bytes())
                            .into_owned()
                            .collect();
                    assert!(pairs.contains(&("token".into(), "kept".into())), "{query}");
                    let afters: Vec<&str> = pairs
                        .iter()
                        .filter(|(key, _)| key == "after")
                        .map(|(_, value)| value.as_str())
                        .collect();
                    assert_eq!(afters.len(), 1, "{query}");
                    mock.afters.lock().unwrap().push(afters[0].to_string());
                    let after: u64 = afters[0].parse().unwrap();
                    // Resends the last item it was told about, as an at-least-once feed may.
                    (after.saturating_sub(1)..3)
                        .map(|seq| {
                            format!("{{\"seq\":{},\"title\":\"item {}\"}}\n", seq + 1, seq + 1)
                        })
                        .collect::<String>()
                },
            ),
        )
        .with_state(mock.clone());
    let url = serve_mock(router).await;
    let inbox = Inbox::start(&format!(
        "name = \"items\"\nurl = \"{url}/items?after=0&token=kept\"\ntransport = \"ndjson\"\ncursor_field = \"seq\"\ntitle = \"/title\""
    ))
    .await;
    let titles = inbox.wait_for_titles("items", 3).await;
    assert_eq!(titles, ["item 1", "item 2", "item 3"]);
    until("a request after 3", || async {
        mock.afters.lock().unwrap().contains(&"3".into())
    })
    .await;
    assert_eq!(mock.afters.lock().unwrap()[0], "0");
    assert_eq!(inbox.titles("items").await.len(), 3);
    inbox.stop().await;
}

#[tokio::test]
async fn raw_feed_takes_each_line_or_each_chunk() {
    let requests = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/lines",
            get(|State(requests): State<Arc<AtomicUsize>>| async move {
                match requests.fetch_add(1, Ordering::SeqCst) {
                    0 => "line one\r\n\nline two",
                    _ => "",
                }
            }),
        )
        .route(
            "/chunks",
            get(|| async {
                let chunks = stream::unfold(0, |n| async move {
                    let chunk = match n {
                        0 => "first chunk",
                        1 => "{\"x\":1}",
                        _ => return None,
                    };
                    sleep(Duration::from_millis(100)).await;
                    Some((Ok::<_, Infallible>(Bytes::from(chunk)), n + 1))
                });
                Body::from_stream(chunks)
            }),
        )
        .with_state(requests.clone());
    let url = serve_mock(router).await;

    let inbox = Inbox::start(&format!(
        "name = \"lines\"\nurl = \"{url}/lines\"\ntransport = \"raw\""
    ))
    .await;
    assert_eq!(
        inbox.wait_for_titles("lines", 2).await,
        ["line one", "line two"]
    );
    until("a reconnect", || async {
        requests.load(Ordering::SeqCst) > 1
    })
    .await;
    assert_eq!(inbox.titles("lines").await.len(), 2);
    inbox.stop().await;

    let inbox = Inbox::start(&format!(
        "name = \"chunks\"\nurl = \"{url}/chunks\"\ntransport = \"raw\"\nsplit = \"chunk\""
    ))
    .await;
    let titles = inbox.wait_for_titles("chunks", 2).await;
    assert_eq!(titles[..2], ["first chunk", r#"{"x":1}"#]);
    inbox.stop().await;
}

#[tokio::test]
async fn a_feed_with_an_unset_token_variable_fails_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let feed: FeedConfig = toml::from_str(
        "name = \"f\"\nurl = \"http://127.0.0.1:1\"\ntransport = \"sse\"\ntoken_env = \"HC_INBOX_TEST_UNSET_VARIABLE\"",
    )
    .unwrap();
    let config = Config {
        socket: Some(dir.path().join("s.sock")),
        db: Some(dir.path().join("inbox.redb")),
        feeds: vec![feed],
        ..Default::default()
    };
    let err = Server::bind(&config).await.err().unwrap();
    assert!(format!("{err:#}").contains("HC_INBOX_TEST_UNSET_VARIABLE"));
}

#[tokio::test]
async fn websocket_feed_pings_only_when_silent_and_reconnects_when_unanswered() {
    #[derive(Default)]
    struct PingServer {
        pings: AtomicUsize,
        connections: AtomicUsize,
        answer_pings: std::sync::atomic::AtomicBool,
        go_silent: std::sync::atomic::AtomicBool,
    }

    let state = Arc::new(PingServer {
        answer_pings: std::sync::atomic::AtomicBool::new(true),
        ..Default::default()
    });
    let router = Router::new()
        .route(
            "/subscribe",
            get(
                |State(state): State<Arc<PingServer>>, upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(move |mut socket| async move {
                        let conn = state.connections.fetch_add(1, Ordering::SeqCst);
                        let open = json!({ "event": "open", "time": 0 }).to_string();
                        if socket.send(WsMessage::text(open)).await.is_err() {
                            return;
                        }
                        if conn == 0 {
                            // Keep sending messages faster than the 500ms ping interval until the
                            // test checks that no idle pings fired and tells us to go silent.
                            let mut seq = 0u64;
                            while !state.go_silent.load(Ordering::SeqCst) {
                                sleep(Duration::from_millis(80)).await;
                                if state.go_silent.load(Ordering::SeqCst) {
                                    break;
                                }
                                seq += 1;
                                let frame = json!({
                                    "event": "message",
                                    "seq": seq,
                                    "id": format!("active-{seq}"),
                                    "time": 0,
                                    "channel": "ci",
                                    "message": format!("msg {seq}"),
                                })
                                .to_string();
                                if socket.send(WsMessage::text(frame)).await.is_err() {
                                    return;
                                }
                                while let Ok(Some(Ok(msg))) =
                                    timeout(Duration::from_millis(10), socket.recv()).await
                                {
                                    if let WsMessage::Text(text) = msg
                                        && text.as_str() == "ping"
                                    {
                                        state.pings.fetch_add(1, Ordering::SeqCst);
                                        if state.answer_pings.load(Ordering::SeqCst) {
                                            let _ = socket.send(WsMessage::text("pong")).await;
                                        }
                                    }
                                }
                            }
                        }
                        while let Some(Ok(msg)) = socket.recv().await {
                            if let WsMessage::Text(text) = msg
                                && text.as_str() == "ping"
                            {
                                state.pings.fetch_add(1, Ordering::SeqCst);
                                if state.answer_pings.load(Ordering::SeqCst) {
                                    let _ = socket.send(WsMessage::text("pong")).await;
                                }
                            }
                        }
                    })
                },
            ),
        )
        .with_state(state.clone());
    let url = serve_mock(router).await;

    let dir = tempfile::Builder::new().prefix("hcf").tempdir().unwrap();
    let feed: FeedConfig = toml::from_str(&format!(
        "name = \"idle\"\nurl = \"{url}/subscribe\"\ntransport = \"websocket\""
    ))
    .unwrap();
    let config = Config {
        socket: Some(socket_in(dir.path())),
        db: Some(dir.path().join("inbox.redb")),
        feeds: vec![feed],
        hc: Some("/usr/bin/false".into()),
        hc_bot: Some("/usr/bin/false".into()),
        ..Default::default()
    };
    let mut server = Server::bind(&config).await.unwrap();
    server.set_shutdown_grace(Duration::from_millis(300));
    server.set_feed_timing(FeedTiming {
        backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        ping: Duration::from_millis(500),
        silence: Duration::from_millis(1200),
    });
    let socket = server.socket_path().to_path_buf();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));
    let inbox = Inbox {
        dir,
        socket,
        stop,
        task,
    };

    // Wait for 10 messages (~900ms+, well past the 500ms ping interval) while the stream stays
    // active, then check pings before letting the mock server go silent.
    inbox.wait_for_titles("idle", 10).await;
    assert_eq!(
        state.pings.load(Ordering::SeqCst),
        0,
        "active message flow must suppress idle pings"
    );
    state.go_silent.store(true, Ordering::SeqCst);

    // Once silent for the ping interval, a ping must be sent.
    until("an idle ping", || async {
        state.pings.load(Ordering::SeqCst) > 0
    })
    .await;

    // When pings go unanswered past silence, the feed reconnects.
    state.answer_pings.store(false, Ordering::SeqCst);
    until("reconnect after silence", || async {
        state.connections.load(Ordering::SeqCst) >= 2
    })
    .await;

    inbox.stop().await;
}
