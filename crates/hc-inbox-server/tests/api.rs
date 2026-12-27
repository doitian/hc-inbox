use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hc_inbox_proto::client::{EventStream, blocking};
use hc_inbox_proto::{
    Address, AddressKind, Answer, AnswerRequest, Client, Endpoint, Event, ListQuery, Op,
    PatchRequest, PublishRequest, Question, ReplyRequest, Resolution, ReviewRequest, Status,
};
use hc_inbox_server::{Config, Server};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const TOKEN: &str = "test-token";

struct TestServer {
    dir: tempfile::TempDir,
    socket: PathBuf,
    tcp: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
}

impl TestServer {
    async fn start() -> Self {
        let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
        Self::start_in(dir).await
    }

    async fn start_in(dir: tempfile::TempDir) -> Self {
        let config = config(&dir);
        let mut server = Server::bind(&config).await.unwrap();
        server.set_shutdown_grace(Duration::from_millis(300));
        let socket = server.socket_path().to_path_buf();
        let tcp = server.tcp_addr().unwrap().to_string();
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            dir,
            socket,
            tcp,
            stop: Some(stop),
            task: Some(task),
        }
    }

    fn unix(&self) -> Client {
        Client::new(Endpoint::Local(self.socket.clone()))
    }

    fn tcp(&self, token: Option<&str>) -> Client {
        Client::new(Endpoint::Tcp {
            authority: self.tcp.clone(),
            token: token.map(str::to_string),
        })
    }

    async fn stop(mut self) -> tempfile::TempDir {
        self.stop.take().unwrap().send(()).unwrap();
        timeout(Duration::from_secs(5), self.task.take().unwrap())
            .await
            .expect("the server stops")
            .unwrap()
            .unwrap();
        self.dir
    }
}

fn config(dir: &tempfile::TempDir) -> Config {
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, TOKEN).unwrap();
    Config {
        socket: Some(socket_in(dir.path())),
        db: Some(dir.path().join("inbox.redb")),
        listen: Some("127.0.0.1:0".parse().unwrap()),
        token_env: None,
        token_file: Some(token_file),
        hc: Some(NO_PROGRAM.into()),
        hc_bot: Some(NO_PROGRAM.into()),
        ..Default::default()
    }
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

/// Stands in for hc and hc-bot, so no test types into a real terminal.
const NO_PROGRAM: &str = "/usr/bin/false";

fn titled(title: &str) -> PublishRequest {
    PublishRequest {
        title: title.into(),
        ..Default::default()
    }
}

async fn next_event(stream: &mut EventStream) -> Event {
    timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("an event arrives")
        .expect("the stream stays open")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_get_list_and_health() {
    let server = TestServer::start().await;
    let client = server.unix();

    let message = client
        .publish(&PublishRequest {
            title: "Deploy failed on main".into(),
            body: "markdown".into(),
            url: Some("https://ci.example/runs/1".into()),
            source: Some("cli".into()),
            sender: Some(Address::new(AddressKind::Hc, "t12")),
            subscribers: vec![Address::user()],
            questions: vec![Question {
                id: String::new(),
                prompt: "Roll back?".into(),
                context: None,
                choices: vec!["Roll back".into(), "Wait".into()],
                recommended: Some("Roll back".into()),
                multi: false,
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(message.id.starts_with("msg_"));
    assert_eq!(message.version, 1);
    assert_eq!(message.url.as_deref(), Some("https://ci.example/runs/1"));
    assert_eq!(
        message.status,
        Status::Pending,
        "a new message only to the user waits for them"
    );
    assert_eq!(message.questions[0].id, "q1");

    let fetched = client.get(&message.id).await.unwrap();
    assert_eq!(fetched, message);
    assert_eq!(fetched.history.len(), 1);

    let listed = client
        .list(&ListQuery {
            subscriber: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].history.is_empty());

    let health = client.health().await.unwrap();
    assert_eq!(health.counts.pending, 1);
    assert_eq!(health.last_seq, 1);

    let err = client.get("msg_missing").await.unwrap_err();
    assert_eq!(err.status(), Some(404));
    let err = client.publish(&titled(" ")).await.unwrap_err();
    assert_eq!(err.status(), Some(422));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idempotency_key_makes_retries_safe() {
    let server = TestServer::start().await;
    let client = server.unix();
    let request = PublishRequest {
        idempotency_key: Some("retry-1".into()),
        ..titled("once")
    };
    let first = client.publish(&request).await.unwrap();
    let again = client.publish(&request).await.unwrap();
    assert_eq!(again.id, first.id);
    assert_eq!(client.list(&ListQuery::default()).await.unwrap().len(), 1);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn patch_checks_the_version_and_applies_all_or_nothing() {
    let server = TestServer::start().await;
    let client = server.unix();
    let message = client.publish(&titled("hello")).await.unwrap();

    let updated = client
        .patch(
            &message.id,
            &PatchRequest {
                if_version: 1,
                ops: vec![
                    Op::AddSubscriber(Address::new(AddressKind::Bot, "triage")),
                    Op::SetStatus(Status::Triage),
                    Op::AddLabel("ci".into()),
                ],
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.version, 2);
    assert_eq!(updated.status, Status::Triage);

    let stale = client
        .patch(
            &message.id,
            &PatchRequest {
                if_version: 1,
                ops: vec![Op::SetStatus(Status::Pending)],
            },
        )
        .await
        .unwrap_err();
    assert!(stale.is_conflict());
    assert_eq!(stale.current().unwrap().version, 2);

    let invalid = client
        .patch(
            &message.id,
            &PatchRequest {
                if_version: 2,
                ops: vec![Op::SetStatus(Status::Pending), Op::SetTitle(String::new())],
            },
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.status(), Some(422));
    let unchanged = client.get(&message.id).await.unwrap();
    assert_eq!(unchanged.version, 2);
    assert_eq!(unchanged.status, Status::Triage);

    let dismissed = client
        .patch(
            &message.id,
            &PatchRequest {
                if_version: 2,
                ops: vec![
                    Op::SetStatus(Status::Done),
                    Op::SetResolution(Resolution::Dismissed),
                ],
            },
        )
        .await
        .unwrap();
    assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn diff_reviews_without_a_repo_or_unknown_kinds_are_rejected() {
    let server = TestServer::start().await;
    let message = server.unix().publish(&titled("review")).await.unwrap();
    let review = r#"{"kind":"diff","base":"main"}"#;
    let publish = send(
        "POST",
        "/v1/messages",
        format!(r#"{{"title":"review","review":{review}}}"#),
    );
    let response = raw_local(&server.socket, &publish).await;
    assert!(response.starts_with("HTTP/1.1 422"), "{review}: {response}");
    assert!(response.contains("needs a repo"), "{review}: {response}");

    let patch = send(
        "PATCH",
        &format!("/v1/messages/{}", message.id),
        format!(r#"{{"if_version":1,"ops":[{{"set_review":{review}}}]}}"#),
    );
    let response = raw_local(&server.socket, &patch).await;
    assert!(response.starts_with("HTTP/1.1 422"), "{review}: {response}");
    assert!(response.contains("needs a repo"), "{review}: {response}");

    let bad_kind = send(
        "POST",
        "/v1/messages",
        r#"{"title":"review","review":{"kind":"last"}}"#.into(),
    );
    let response = raw_local(&server.socket, &bad_kind).await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");

    let accepted = server
        .unix()
        .patch(
            &message.id,
            &PatchRequest {
                if_version: 1,
                ops: vec![Op::SetReview(Some(ReviewRequest::Diff {
                    repo: Some("/work/app".into()),
                    base: Some("main".into()),
                    commit: None,
                    pr: None,
                    staged: false,
                    unstaged: false,
                    uncommitted: false,
                    terminal: None,
                }))],
            },
        )
        .await
        .unwrap();
    assert!(accepted.review.is_some());

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_bodies_are_bad_requests() {
    let server = TestServer::start().await;
    let message = server.unix().publish(&titled("hello")).await.unwrap();

    let response = raw_local(
        &server.socket,
        &format!(
            "PATCH /v1/messages/{} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{{\"ops\":[]}}",
            message.id
        ),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.contains("if_version"), "{response}");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_and_replies() {
    let server = TestServer::start().await;
    let client = server.unix();
    let message = client
        .publish(&PublishRequest {
            sender: Some(Address::new(AddressKind::Hc, "t12")),
            questions: vec![Question {
                id: "q1".into(),
                prompt: "Roll back?".into(),
                context: None,
                choices: vec!["Roll back".into(), "Wait".into()],
                recommended: None,
                multi: false,
            }],
            ..titled("Deploy failed")
        })
        .await
        .unwrap();

    let bad = client
        .answer(
            &message.id,
            &AnswerRequest {
                if_version: None,
                answers: vec![Answer {
                    question: "q1".into(),
                    selected: vec!["Maybe".into()],
                    other: None,
                    note: None,
                }],
                done: false,
                dismiss: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(bad.status(), Some(422));

    let answered = client
        .answer(
            &message.id,
            &AnswerRequest {
                if_version: Some(1),
                answers: vec![Answer {
                    question: "q1".into(),
                    selected: vec!["Roll back".into()],
                    other: None,
                    note: Some("after 5pm".into()),
                }],
                done: true,
                dismiss: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(answered.status, Status::Done);
    assert_eq!(answered.resolution, Some(Resolution::Answered));

    let replied = client
        .reply(
            &message.id,
            &ReplyRequest {
                from: Some(Address::new(AddressKind::Bot, "triage")),
                text: Some("Rolled back".into()),
                answers: vec![],
            },
        )
        .await
        .unwrap();
    assert_eq!(replied.version, 3);
    let empty = client
        .reply(&message.id, &ReplyRequest::default())
        .await
        .unwrap_err();
    assert_eq!(empty.status(), Some(422));

    let open = client.publish(&titled("Never mind")).await.unwrap();
    let nothing = send(
        "POST",
        &format!("/v1/messages/{}/answers", open.id),
        "{}".to_string(),
    );
    let response = raw_local(&server.socket, &nothing).await;
    assert!(response.starts_with("HTTP/1.1 422"), "{response}");
    let dismiss = send(
        "POST",
        &format!("/v1/messages/{}/answers", open.id),
        r#"{"dismiss":true}"#.to_string(),
    );
    let response = raw_local(&server.socket, &dismiss).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let dismissed = client.get(&open.id).await.unwrap();
    assert_eq!(dismissed.status, Status::Done);
    assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));
    assert_eq!(
        serde_json::to_value(dismissed.history.last().unwrap()).unwrap()["dismissed"],
        true
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn event_stream_replays_follows_and_resumes() {
    let server = TestServer::start().await;
    let client = server.unix();
    let first = client.publish(&titled("first")).await.unwrap();

    let mut all = client.events(Some(0)).await.unwrap();
    let mut live = client.events(None).await.unwrap();
    let event = next_event(&mut all).await;
    assert_eq!(event.seq, 1);
    assert_eq!(event.message().unwrap().id, first.id);
    assert_eq!(event.event_name(), "created");

    client
        .patch(
            &first.id,
            &PatchRequest {
                if_version: 1,
                ops: vec![Op::SetStatus(Status::Triage)],
            },
        )
        .await
        .unwrap();
    for stream in [&mut all, &mut live] {
        let event = next_event(stream).await;
        assert_eq!(event.seq, 2);
        assert_eq!(event.event_name(), "updated");
        assert_eq!(event.message().unwrap().status, Status::Triage);
        assert!(event.message().unwrap().history.is_empty());
    }

    let second = client.publish(&titled("second")).await.unwrap();
    let mut resumed = client.events(Some(2)).await.unwrap();
    let event = next_event(&mut resumed).await;
    assert_eq!(event.seq, 3);
    assert_eq!(event.message().unwrap().id, second.id);

    let response = raw_local_head(
        &server.socket,
        "GET /v1/events?after=0 HTTP/1.1\r\nHost: x\r\nLast-Event-ID: 2\r\n\r\n",
        "\"seq\":3",
    )
    .await;
    assert!(response.contains("id: 3\n"), "{response}");
    assert!(
        !response.contains("id: 1\n"),
        "Last-Event-ID wins: {response}"
    );
    assert!(response.contains("event: created\n"), "{response}");

    assert_eq!(next_event(&mut all).await.seq, 3);
    server.stop().await;
    assert!(
        timeout(Duration::from_secs(5), all.next())
            .await
            .unwrap()
            .is_none(),
        "shutdown ends the stream"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_requires_the_bearer_token() {
    let server = TestServer::start().await;

    let health = server.tcp(Some(TOKEN)).health().await.unwrap();
    assert_eq!(health.version, env!("CARGO_PKG_VERSION"));

    for client in [server.tcp(None), server.tcp(Some("wrong"))] {
        assert_eq!(client.health().await.unwrap_err().status(), Some(401));
        assert_eq!(
            client.events(Some(0)).await.unwrap_err().status(),
            Some(401)
        );
        assert_eq!(
            client.publish(&titled("x")).await.unwrap_err().status(),
            Some(401)
        );
    }
    assert_eq!(
        server
            .tcp(Some(TOKEN))
            .publish(&titled("over tcp"))
            .await
            .unwrap()
            .version,
        1
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tcp_without_a_token_does_not_start() {
    let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
    let config = Config {
        token_file: None,
        token_env: Some("HC_INBOX_TEST_TOKEN_THAT_IS_NOT_SET".into()),
        ..config(&dir)
    };
    let err = Server::bind(&config).await.err().unwrap();
    assert!(err.to_string().contains("no token"), "{err}");
    assert!(!dir.path().join("s.sock").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn payload_numbers_are_kept_exactly() {
    let server = TestServer::start().await;
    let body = r#"{"title":"big","payload":{"n":18446744073709551617}}"#;
    let response = raw_local(
        &server.socket,
        &format!(
            "POST /v1/messages HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 201"), "{response}");
    assert!(
        response.contains(r#""payload":{"n":18446744073709551617}"#),
        "{response}"
    );

    let id = server.unix().list(&ListQuery::default()).await.unwrap()[0]
        .id
        .clone();
    let response = raw_local(
        &server.socket,
        &format!("GET /v1/messages/{id} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(
        response.contains(r#""payload":{"n":18446744073709551617}"#),
        "{response}"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn multiline_payloads_replay_over_the_event_stream() {
    let server = TestServer::start().await;
    for (title, ending) in [("lf", "\n"), ("crlf", "\r\n"), ("cr", "\r")] {
        let body = format!(
            "{{\"title\":\"{title}\",\"payload\":{{{ending}\"n\":{ending}18446744073709551617{ending}}}}}"
        );
        let response = raw_local(
            &server.socket,
            &format!(
                "POST /v1/messages HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 201"), "{response}");
        let stored = format!("\"payload\":{{{ending}\"n\":{ending}18446744073709551617{ending}}}");
        assert!(
            response.contains(&stored),
            "{title} keeps its text: {response}"
        );
    }
    let compact = r#"{"n":18446744073709551617}"#;

    let mut stream = server.unix().events(Some(0)).await.unwrap();
    for title in ["lf", "crlf", "cr"] {
        let event = next_event(&mut stream).await;
        assert_eq!(event.message().unwrap().title, title);
        assert_eq!(
            event.message().unwrap().payload.as_ref().unwrap().get(),
            compact
        );
    }

    let socket = server.socket.clone();
    tokio::task::spawn_blocking(move || {
        let client = blocking::Client::new(Endpoint::Local(socket)).unwrap();
        let titles: Vec<String> = client
            .events(Some(0))
            .unwrap()
            .take(3)
            .map(|event| {
                let event = event.unwrap();
                let msg = event.message().unwrap();
                assert_eq!(msg.payload.as_ref().unwrap().get(), compact);
                msg.title.clone()
            })
            .collect();
        assert_eq!(titles, ["lf", "crlf", "cr"]);
    })
    .await
    .unwrap();

    let raw = raw_local_head(
        &server.socket,
        "GET /v1/events?after=0 HTTP/1.1\r\nHost: x\r\n\r\n",
        "\"title\":\"cr\"",
    )
    .await;
    let data: Vec<&str> = raw
        .split('\n')
        .filter(|line| line.starts_with("data:"))
        .collect();
    assert_eq!(data.len(), 3, "one data line per event: {raw:?}");
    assert!(data.iter().all(|line| !line.contains('\r')), "{raw:?}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_server_on_the_same_socket_with_another_database_fails() {
    let server = TestServer::start().await;
    let other = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
    let config = Config {
        socket: Some(server.socket.clone()),
        ..config(&other)
    };
    let err = Server::bind(&config).await.err().unwrap();
    let expected = if cfg!(windows) {
        "another server is listening"
    } else {
        "another server owns"
    };
    assert!(err.to_string().contains(expected), "{err:#}");

    let id = server
        .unix()
        .publish(&titled("still here"))
        .await
        .unwrap()
        .id;
    assert_eq!(server.unix().get(&id).await.unwrap().title, "still here");
    let socket = server.socket.clone();
    server.stop().await;
    assert!(!socket.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subscriber_that_stops_reading_does_not_block_shutdown() {
    let server = TestServer::start().await;
    let client = server.unix();
    let body = "x".repeat(64 * 1024);
    for n in 0..64 {
        client
            .publish(&PublishRequest {
                body: body.clone(),
                ..titled(&format!("m{n}"))
            })
            .await
            .unwrap();
    }
    let mut stalled = hc_inbox_proto::local::connect(&server.socket)
        .await
        .unwrap();
    stalled
        .write_all(b"GET /v1/events?after=0 HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0u8; 1024];
    let n = timeout(Duration::from_secs(5), stalled.read(&mut first))
        .await
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first[..n]).starts_with("HTTP/1.1 200"));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    let dir = server.stop().await;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "took {:?}",
        started.elapsed()
    );
    drop(stalled);

    let server = TestServer::start_in(dir).await;
    assert_eq!(server.unix().health().await.unwrap().last_seq, 64);
    server.stop().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_not_a_socket_is_left_alone() {
    let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
    let path = dir.path().join("s.sock");
    std::fs::write(&path, "keep").unwrap();
    let err = Server::bind(&config(&dir)).await.err().unwrap();
    assert!(err.to_string().contains("not a socket"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_socket_that_is_not_a_named_pipe_is_refused() {
    let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
    let config = Config {
        socket: Some(dir.path().join("s.sock")),
        ..config(&dir)
    };
    let err = Server::bind(&config).await.err().unwrap();
    assert!(err.to_string().contains("must be a named pipe"), "{err}");
    let err = Client::new(Endpoint::Local(dir.path().join("s.sock")))
        .health()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is not a named pipe"), "{err}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn socket_is_private_and_removed_on_stop() {
    use std::os::unix::fs::PermissionsExt;

    let server = TestServer::start().await;
    let mode = std::fs::metadata(&server.socket)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let socket = server.socket.clone();
    server.stop().await;
    assert!(!socket.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_server_on_the_same_database_fails_and_state_survives_a_restart() {
    let server = TestServer::start().await;
    let id = server.unix().publish(&titled("keep me")).await.unwrap().id;

    let err = Server::bind(&config(&server.dir)).await.err().unwrap();
    assert!(
        format!("{err:#}").contains("inbox.redb"),
        "fails on the database: {err:#}"
    );
    server
        .unix()
        .health()
        .await
        .expect("the running server keeps its socket");

    let dir = server.stop().await;
    #[cfg(unix)]
    std::os::unix::net::UnixListener::bind(dir.path().join("s.sock")).unwrap();
    let server = TestServer::start_in(dir).await;
    let message = server.unix().get(&id).await.unwrap();
    assert_eq!(message.title, "keep me");
    assert_eq!(server.unix().health().await.unwrap().last_seq, 1);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn blocking_client_works_over_both_listeners() {
    let server = TestServer::start().await;
    let socket = server.socket.clone();
    let tcp = server.tcp.clone();
    tokio::task::spawn_blocking(move || {
        let unix = blocking::Client::new(Endpoint::Local(socket)).unwrap();
        let message = unix.publish(&titled("blocking")).unwrap();
        let mut events = unix.events(Some(0)).unwrap();
        assert_eq!(
            events.next().unwrap().unwrap().message().unwrap().id,
            message.id
        );

        let tcp = blocking::Client::new(Endpoint::Tcp {
            authority: tcp,
            token: Some(TOKEN.into()),
        })
        .unwrap();
        assert_eq!(tcp.get(&message.id).unwrap().title, "blocking");
    })
    .await
    .unwrap();
    server.stop().await;
}

/// A request with a JSON body, for [`raw_local`].
fn send(method: &str, path: &str, body: String) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn raw_local(socket: &Path, request: &str) -> String {
    let mut stream = hc_inbox_proto::local::connect(socket).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

/// Reads a streaming response until it contains `until`.
async fn raw_local_head(socket: &Path, request: &str, until: &str) -> String {
    let mut stream = hc_inbox_proto::local::connect(socket).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    while !String::from_utf8_lossy(&response).contains(until) {
        let n = timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            n > 0,
            "closed early: {}",
            String::from_utf8_lossy(&response)
        );
        response.extend_from_slice(&buf[..n]);
    }
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_purges_old_done_messages_at_start_and_counts_events_on() {
    let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
    let (old, last) = {
        let store = hc_inbox_server::Store::open(&dir.path().join("inbox.redb")).unwrap();
        let (message, _) = store
            .publish(PublishRequest {
                idempotency_key: Some("k".into()),
                ..titled("old")
            })
            .unwrap();
        store
            .answer(
                &message.id,
                AnswerRequest {
                    dismiss: true,
                    ..Default::default()
                },
            )
            .unwrap();
        (message.id, store.last_seq())
    };
    let config = Config {
        purge_after: Some(jiff::SignedDuration::ZERO),
        ..config(&dir)
    };
    let mut server = Server::bind(&config).await.unwrap();
    server.set_shutdown_grace(Duration::from_millis(300));
    let client = Client::new(Endpoint::Local(server.socket_path().to_path_buf()));
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));

    let deadline = Instant::now() + Duration::from_secs(5);
    while client.get(&old).await.is_ok() {
        assert!(Instant::now() < deadline, "the done message is purged");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let retry = client
        .publish(&PublishRequest {
            idempotency_key: Some("k".into()),
            ..titled("old")
        })
        .await
        .unwrap_err();
    assert_eq!(retry.status(), Some(410), "{retry}");
    let mut events = client.events(Some(0)).await.unwrap();
    let purged = next_event(&mut events).await;
    assert_eq!(purged.seq, last + 1);
    assert_eq!(purged.event_name(), "purged");
    assert!(matches!(
        &purged.body,
        hc_inbox_proto::EventBody::Purged { ids, .. } if ids == &vec![old.clone()]
    ));

    let next = client.publish(&titled("next")).await.unwrap();
    let event = next_event(&mut events).await;
    assert_eq!(
        (event.seq, event.message().unwrap().id.as_str()),
        (last + 2, next.id.as_str())
    );

    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn health_long_polls_on_waiting_and_after_and_rejects_bad_queries() {
    let server = TestServer::start().await;
    let client = server.unix();

    let bad = raw_local(
        &server.socket,
        "GET /v1/health?unknown=1 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");

    let err = client
        .health_wait(&hc_inbox_proto::HealthQuery {
            waiting: true,
            status: Some(Status::Pending),
            if_count: Some(0),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(422));

    let waiter = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .health_wait(&hc_inbox_proto::HealthQuery {
                    waiting: true,
                    if_count: Some(0),
                    timeout: Some(5),
                    ..Default::default()
                })
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished());

    let msg = client.publish(&titled("wake up")).await.unwrap();
    let woken = timeout(Duration::from_secs(2), waiter)
        .await
        .expect("woken on pending publish")
        .unwrap();
    assert_eq!(woken.counts.waiting, 1);
    assert_eq!(woken.counts.pending, 1);

    // Timeout returns 200 with current counts when unchanged.
    let started = Instant::now();
    let timed_out = client
        .health_wait(&hc_inbox_proto::HealthQuery {
            waiting: true,
            if_count: Some(1),
            timeout: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(900));
    assert_eq!(timed_out.counts.waiting, 1);

    // Waiting on `after` wakes when the message is dismissed.
    let seq = timed_out.last_seq;
    let after_waiter = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .health_wait(&hc_inbox_proto::HealthQuery {
                    after: Some(seq),
                    timeout: Some(5),
                    ..Default::default()
                })
                .await
                .unwrap()
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    client
        .answer(
            &msg.id,
            &AnswerRequest {
                dismiss: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after_health = timeout(Duration::from_secs(2), after_waiter)
        .await
        .expect("woken on seq advance")
        .unwrap();
    assert!(after_health.last_seq > seq);
    assert_eq!(after_health.counts.waiting, 0);
    assert_eq!(after_health.counts.done, 1);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn omit_payload_and_event_filters_narrow_lists_and_streams() {
    let server = TestServer::start().await;
    let client = server.unix();

    let first = client
        .publish(&PublishRequest {
            payload: Some(hc_inbox_proto::Payload::from_json(r#"{"secret":42}"#).unwrap()),
            ..titled("with payload")
        })
        .await
        .unwrap();
    let listed = client
        .list(&ListQuery {
            omit_payload: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].payload.is_none());
    assert!(client.get(&first.id).await.unwrap().payload.is_some());

    let mut filtered = client
        .events_with(&hc_inbox_proto::EventsQuery {
            after: Some(0),
            message: Some(first.id.clone()),
            events: Some("replied,answered".into()),
            omit_payload: true,
            ..Default::default()
        })
        .await
        .unwrap();

    client
        .patch(
            &first.id,
            &PatchRequest {
                if_version: first.version,
                ops: vec![Op::AddLabel("ignored-by-filter".into())],
            },
        )
        .await
        .unwrap();
    client
        .reply(
            &first.id,
            &hc_inbox_proto::ReplyRequest {
                text: Some("looks good".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let ev = next_event(&mut filtered).await;
    assert_eq!(ev.event_name(), "replied");
    assert!(ev.message().unwrap().payload.is_none());
    assert_eq!(ev.counts.waiting, 1);

    client
        .answer(
            &first.id,
            &AnswerRequest {
                done: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let answered = next_event(&mut filtered).await;
    assert_eq!(answered.event_name(), "answered");
    let hc_inbox_proto::EventBody::Message {
        previous_status, ..
    } = &answered.body
    else {
        panic!("expected message event");
    };
    assert_eq!(*previous_status, Some(Status::Pending));
    assert_eq!(answered.counts.waiting, 0);
    assert_eq!(answered.counts.done, 1);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sse_keep_alive_runs_on_tcp_only() {
    let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
    let cfg = config(&dir);
    let mut server = Server::bind(&cfg).await.unwrap();
    server.set_shutdown_grace(Duration::from_millis(300));
    server.set_tcp_sse_keep_alive(Duration::from_millis(100));
    let socket = server.socket_path().to_path_buf();
    let tcp = server.tcp_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));

    let mut local_stream = hc_inbox_proto::local::connect(&socket).await.unwrap();
    local_stream
        .write_all(b"GET /v1/events HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    let mut tcp_stream = tokio::net::TcpStream::connect(tcp).await.unwrap();
    tcp_stream
        .write_all(
            format!(
                "GET /v1/events HTTP/1.1\r\nHost: {tcp}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();

    async fn read_headers(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> (String, String) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            let n = timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "closed before headers");
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if let Some(pos) = text.find("\r\n\r\n") {
                return (text[..pos].to_owned(), text[pos + 4..].to_owned());
            }
        }
    }

    let (local_headers, local_rest) = read_headers(&mut local_stream).await;
    assert!(local_headers.starts_with("HTTP/1.1 200"), "{local_headers}");
    assert!(
        local_rest.is_empty(),
        "unexpected initial bytes on local stream: {local_rest:?}"
    );

    let (tcp_headers, mut tcp_body) = read_headers(&mut tcp_stream).await;
    assert!(tcp_headers.starts_with("HTTP/1.1 200"), "{tcp_headers}");

    // TCP should receive a keep-alive comment while idle.
    let mut chunk = [0u8; 1024];
    let deadline = Instant::now() + Duration::from_secs(2);
    while !tcp_body.contains(":\n\n") && !tcp_body.contains(": ") {
        assert!(
            Instant::now() < deadline,
            "expected SSE keep-alive on TCP, got: {tcp_body:?}"
        );
        let n = timeout(Duration::from_secs(2), tcp_stream.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "TCP stream closed early");
        tcp_body.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }

    // Local stream must remain completely silent while idle (no keep-alive wakeups).
    let idle_read = timeout(Duration::from_millis(350), local_stream.read(&mut chunk)).await;
    assert!(
        idle_read.is_err(),
        "local SSE stream sent unexpected idle bytes: {:?}",
        idle_read.map(|r| r.map(|n| String::from_utf8_lossy(&chunk[..n]).into_owned()))
    );

    // Live events still arrive promptly on both listeners.
    let client = Client::new(Endpoint::Local(socket));
    client.publish(&titled("live event")).await.unwrap();

    let mut local_body = String::new();
    while !local_body.contains("\"title\":\"live event\"") {
        let n = timeout(Duration::from_secs(2), local_stream.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        local_body.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }
    while !tcp_body.contains("\"title\":\"live event\"") {
        let n = timeout(Duration::from_secs(2), tcp_stream.read(&mut chunk))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0);
        tcp_body.push_str(&String::from_utf8_lossy(&chunk[..n]));
    }

    drop(local_stream);
    drop(tcp_stream);
    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), task)
        .await
        .expect("the server stops")
        .unwrap()
        .unwrap();
}
