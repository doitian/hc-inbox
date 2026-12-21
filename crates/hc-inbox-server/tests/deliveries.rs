//! Forward rules and deliveries, against fake `hc` and `hc-bot` programs that log what they are given and a mock
//! HTTP receiver.
//!
//! The fakes are shell scripts, so these run on Unix only; what they cover doesn't depend on the platform.
#![cfg(unix)]

use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use hc_inbox_proto::terminal::INBOX_PREFIX;
use hc_inbox_proto::{
    Address, AddressKind, Answer, AnswerRequest, Client, Endpoint, HistoryEvent, Message,
    PublishRequest, Question, Reply, ReplyRequest, Resolution, ReviewRequest, Status,
};
use hc_inbox_server::{Config, DeliveryTiming, Server, signature};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

const SECRET: &str = "delivery-secret";

/// Logs each call as its arguments and its stdin, separated by US (0x1f), one call per line. While `<name>.fail`
/// holds a number above 0, it counts it down and fails.
const FAKE: &str = r#"#!/bin/sh
dir='DIR'
name='NAME'
input=$(cat)
{ for arg; do printf '%s\037' "$arg"; done; printf '%s\n' "$input"; } >> "$dir/$name.log"
if [ -f "$dir/$name.fail" ]; then
  left=$(cat "$dir/$name.fail")
  if [ "$left" -gt 0 ]; then
    echo $((left - 1)) > "$dir/$name.fail"
    echo '{"error":{"kind":"busy","message":"the terminal is busy"}}' >&2
    exit 1
  fi
fi
echo '{}'
"#;

struct Inbox {
    dir: tempfile::TempDir,
    socket: PathBuf,
    stop: oneshot::Sender<()>,
    task: JoinHandle<anyhow::Result<()>>,
}

/// A call to a fake program.
#[derive(Debug, Clone, PartialEq)]
struct Call {
    args: Vec<String>,
    stdin: String,
}

impl Inbox {
    async fn start(rules: &str) -> Self {
        let dir = tempfile::Builder::new().prefix("hcd").tempdir().unwrap();
        for name in ["hc", "hc-bot"] {
            let path = dir.path().join(name);
            let script = FAKE
                .replace("DIR", &dir.path().display().to_string())
                .replace("NAME", name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.path().join("secret"), SECRET).unwrap();
        Self::start_in(dir, rules).await
    }

    async fn start_in(dir: tempfile::TempDir, rules: &str) -> Self {
        let mut config: Config = toml::from_str(rules).unwrap();
        config.socket = Some(dir.path().join("s.sock"));
        config.db = Some(dir.path().join("inbox.redb"));
        config.hc = Some(dir.path().join("hc"));
        config.hc_bot = Some(dir.path().join("hc-bot"));
        config.http_secret_file = Some(dir.path().join("secret"));
        let mut server = Server::bind(&config).await.unwrap();
        server.set_shutdown_grace(Duration::from_millis(300));
        server.set_delivery_timing(DeliveryTiming {
            backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(400),
            attempts: 4,
            timeout: Duration::from_secs(10),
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

    fn client(&self) -> Client {
        Client::new(Endpoint::Local(self.socket.clone()))
    }

    fn fail(&self, program: &str, times: u32) {
        std::fs::write(
            self.dir.path().join(format!("{program}.fail")),
            times.to_string(),
        )
        .unwrap();
    }

    fn calls(&self, program: &str) -> Vec<Call> {
        calls(&self.dir.path().join(format!("{program}.log")))
    }

    async fn wait_for_calls(&self, program: &str, count: usize) -> Vec<Call> {
        until(&format!("{count} calls of {program}"), || async {
            self.calls(program).len() >= count
        })
        .await;
        self.calls(program)
    }

    /// The message's `delivered` entries as (to, reply, ok, attempt, retried), once there are `count`.
    async fn delivered(&self, id: &str, count: usize) -> Vec<(String, bool, bool, u32, bool)> {
        let client = self.client();
        let read = || async {
            client
                .get(id)
                .await
                .unwrap()
                .history
                .into_iter()
                .filter_map(|entry| match entry.event {
                    HistoryEvent::Delivered {
                        to,
                        reply,
                        ok,
                        attempt,
                        retry_at,
                        ..
                    } => Some((to.to_string(), reply, ok, attempt, retry_at.is_some())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        until(&format!("{count} deliveries of {id}"), || async {
            read().await.len() >= count
        })
        .await;
        read().await
    }

    async fn stop(self) -> tempfile::TempDir {
        self.stop.send(()).unwrap();
        timeout(Duration::from_secs(5), self.task)
            .await
            .expect("the server stops")
            .unwrap()
            .unwrap();
        self.dir
    }
}

fn calls(log: &Path) -> Vec<Call> {
    let Ok(text) = std::fs::read_to_string(log) else {
        return Vec::new();
    };
    // A fake program writes its line in several pieces, so a line without its newline is still being written.
    let complete = text.rfind('\n').map_or("", |end| &text[..end]);
    complete
        .lines()
        .map(|line| {
            let mut parts: Vec<String> = line.split('\u{1f}').map(str::to_owned).collect();
            let stdin = parts.pop().unwrap_or_default();
            Call { args: parts, stdin }
        })
        .collect()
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

fn roll_back() -> Question {
    Question {
        id: String::new(),
        prompt: "Roll back?".into(),
        context: None,
        choices: vec!["Roll back".into(), "Wait".into()],
        recommended: None,
        multi: false,
    }
}

fn answer(question: &str, choice: &str) -> Answer {
    Answer {
        question: question.into(),
        selected: vec![choice.into()],
        other: None,
        note: None,
    }
}

/// The reply a call of the fake `hc` was asked to type into `terminal`.
fn typed_reply(call: &Call, terminal: &str) -> Reply {
    assert_eq!(call.args[..4], ["send", "--json", "--", terminal]);
    let line = call.args[4]
        .strip_prefix(INBOX_PREFIX)
        .expect("the inbox prefix");
    serde_json::from_str(line).unwrap()
}

const TRIAGE_RULE: &str = r#"
[[forward]]
name = "triage-webhooks"
match = { source = "feed:*", status = "new" }
to = "bot:triage"
set_status = "triage"
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_message_and_the_replies_reach_the_bot_and_the_sender() {
    let inbox = Inbox::start(TRIAGE_RULE).await;
    let client = inbox.client();
    let message = client
        .publish(&PublishRequest {
            title: "Deploy failed".into(),
            source: Some("feed:ci".into()),
            sender: Some(Address::new(AddressKind::Hc, "t12")),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(message.status, Status::Triage);

    let calls = inbox.wait_for_calls("hc-bot", 1).await;
    assert_eq!(calls[0].args, ["send", "triage", "-"]);
    let sent: Message = serde_json::from_str(&calls[0].stdin).unwrap();
    assert_eq!(sent.id, message.id);
    assert_eq!(sent.status, Status::Triage);
    assert_eq!(sent.version, message.version);
    assert_eq!(
        inbox.delivered(&message.id, 1).await,
        [("bot:triage".into(), false, true, 1, false)]
    );

    let message = client
        .patch(
            &message.id,
            &hc_inbox_proto::PatchRequest {
                if_version: message.version,
                ops: vec![
                    hc_inbox_proto::Op::AddSubscriber(Address::user()),
                    hc_inbox_proto::Op::AddQuestion(roll_back()),
                    hc_inbox_proto::Op::SetStatus(Status::Pending),
                ],
            },
        )
        .await
        .expect("the delivery record left the version as the bot read it");

    client
        .answer(
            &message.id,
            &AnswerRequest {
                answers: vec![answer("q1", "Wait")],
                done: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let calls = inbox.wait_for_calls("hc-bot", 2).await;
    let reply: Reply = serde_json::from_str(&calls[1].stdin).unwrap();
    assert_eq!(reply.in_reply_to, message.id);
    assert_eq!(reply.from, Address::user());
    assert_eq!(
        reply.original_sender,
        Some(Address::new(AddressKind::Hc, "t12"))
    );
    assert_eq!(reply.resolution, Some(Resolution::Answered));
    let calls = inbox.wait_for_calls("hc", 1).await;
    assert_eq!(
        typed_reply(&calls[0], "t12"),
        reply,
        "the sender hears the user's answer as the bot does"
    );

    client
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
    let calls = inbox.wait_for_calls("hc", 2).await;
    let reply = typed_reply(&calls[1], "t12");
    assert_eq!(reply.text.as_deref(), Some("Rolled back"));
    assert_eq!(reply.resolution, None);
    assert_eq!(
        inbox.calls("hc-bot").len(),
        2,
        "the bot hears nothing of its own reply"
    );

    inbox.stop().await;
}

/// An agent asks the user alone, as `hc-inbox-cli publish --to user --status pending --question …` does, and ends its
/// turn without watching the message.
#[tokio::test(flavor = "multi_thread")]
async fn the_users_answer_and_a_dismissal_are_typed_to_the_agent_that_asked() {
    let inbox = Inbox::start("").await;
    let client = inbox.client();
    let ask = |title: &str| PublishRequest {
        title: title.into(),
        source: Some("cli".into()),
        sender: Some(Address::new(AddressKind::Hc, "t1t0")),
        subscribers: vec![Address::user()],
        status: Some(Status::Pending),
        questions: vec![roll_back(), roll_back()],
        ..Default::default()
    };
    let message = client.publish(&ask("Confirm the design")).await.unwrap();
    assert_eq!(message.status, Status::Pending);

    let one = |question: &str, done| AnswerRequest {
        answers: vec![answer(question, "Wait")],
        done,
        ..Default::default()
    };
    client.answer(&message.id, &one("q1", false)).await.unwrap();
    client.answer(&message.id, &one("q2", true)).await.unwrap();
    let calls = inbox.wait_for_calls("hc", 1).await;
    let reply = typed_reply(&calls[0], "t1t0");
    assert_eq!(reply.in_reply_to, message.id);
    assert_eq!(reply.from, Address::user());
    assert_eq!(reply.resolution, Some(Resolution::Answered));
    assert_eq!(
        reply.answers,
        [answer("q1", "Wait"), answer("q2", "Wait")],
        "every answer, in one reply, once the message is finished"
    );
    assert_eq!(
        inbox.delivered(&message.id, 1).await,
        [("hc:t1t0".into(), true, true, 1, false)]
    );

    let dismissed = client.publish(&ask("Never mind")).await.unwrap();
    client
        .answer(&dismissed.id, &one("q1", false))
        .await
        .unwrap();
    let dismissed = client
        .answer(
            &dismissed.id,
            &AnswerRequest {
                dismiss: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(dismissed.status, Status::Done);
    assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));
    let calls = inbox.wait_for_calls("hc", 2).await;
    let reply = typed_reply(&calls[1], "t1t0");
    assert_eq!(reply.in_reply_to, dismissed.id);
    assert_eq!(reply.resolution, Some(Resolution::Dismissed));
    assert_eq!(dismissed.answers, [answer("q1", "Wait")]);
    assert!(
        reply.answers.is_empty(),
        "an answer given before dismissing stays on the message and out of the reply"
    );

    inbox.stop().await;
}

/// A TUI from before this change, such as one left running across an upgrade, finishes a message with an answer
/// that answers nothing as soon as a diff or last review opens, before the user has reviewed anything.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_tuis_close_as_a_review_opens_types_nothing_to_the_agent() {
    let inbox = Inbox::start("").await;
    let client = inbox.client();
    let review = client
        .publish(&PublishRequest {
            title: "Review my change".into(),
            source: Some("cli".into()),
            sender: Some(Address::new(AddressKind::Hc, "t12")),
            subscribers: vec![Address::user()],
            status: Some(Status::Pending),
            review: Some(ReviewRequest::Diff {
                repo: None,
                base: None,
                commit: None,
                pr: None,
                staged: false,
                unstaged: false,
                uncommitted: true,
                terminal: Some("t12".into()),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let legacy = AnswerRequest {
        if_version: Some(review.version),
        done: true,
        ..Default::default()
    };
    assert_eq!(
        serde_json::to_string(&legacy).unwrap(),
        r#"{"if_version":1,"answers":[],"done":true}"#,
        "what the released TUI sends"
    );
    let closed = client.answer(&review.id, &legacy).await.unwrap();
    assert_eq!(closed.resolution, Some(Resolution::Answered));

    let dismissed = client
        .publish(&PublishRequest {
            title: "Review this too".into(),
            sender: review.sender.clone(),
            subscribers: vec![Address::user()],
            status: Some(Status::Pending),
            review: review.review.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    client
        .answer(
            &dismissed.id,
            &AnswerRequest {
                dismiss: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let calls = inbox.wait_for_calls("hc", 1).await;
    let reply = typed_reply(&calls[0], "t12");
    assert_eq!(
        reply.in_reply_to, dismissed.id,
        "deliveries to one terminal keep their order, so the close sent none"
    );
    assert_eq!(reply.resolution, Some(Resolution::Dismissed));
    let closed = client.get(&review.id).await.unwrap();
    assert!(
        !closed
            .history
            .iter()
            .any(|entry| entry.event.name() == "delivered"),
        "{:?}",
        closed.history
    );

    inbox.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_are_retried_with_backoff_then_given_up() {
    let inbox = Inbox::start("").await;
    let client = inbox.client();
    inbox.fail("hc", 2);
    let first = client
        .publish(&PublishRequest {
            title: "first".into(),
            subscribers: vec![Address::new(AddressKind::Hc, "t5")],
            ..Default::default()
        })
        .await
        .unwrap();
    let second = client
        .publish(&PublishRequest {
            title: "second".into(),
            subscribers: vec![Address::new(AddressKind::Hc, "t5")],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        inbox.delivered(&first.id, 3).await,
        [
            ("hc:t5".into(), false, false, 1, true),
            ("hc:t5".into(), false, false, 2, true),
            ("hc:t5".into(), false, true, 3, false),
        ]
    );
    inbox.delivered(&second.id, 1).await;
    let titles: Vec<String> = inbox
        .calls("hc")
        .iter()
        .map(|call| {
            let line = call.args[4].strip_prefix(INBOX_PREFIX).unwrap();
            serde_json::from_str::<Message>(line).unwrap().title
        })
        .collect();
    assert_eq!(
        titles,
        ["first", "first", "first", "second"],
        "one address gets its deliveries in order"
    );
    let shown = client.get(&first.id).await.unwrap();
    let HistoryEvent::Delivered { error, .. } = &shown.history[1].event else {
        panic!("{:?}", shown.history[1]);
    };
    assert_eq!(error.as_deref(), Some("the terminal is busy"));

    inbox.fail("hc-bot", 100);
    let doomed = client
        .publish(&PublishRequest {
            title: "doomed".into(),
            subscribers: vec![Address::new(AddressKind::Bot, "gone")],
            ..Default::default()
        })
        .await
        .unwrap();
    let delivered = inbox.delivered(&doomed.id, 4).await;
    assert_eq!(delivered.len(), 4);
    assert_eq!(delivered[3], ("bot:gone".into(), false, false, 4, false));
    sleep(Duration::from_millis(600)).await;
    assert_eq!(
        inbox.calls("hc-bot").len(),
        4,
        "given up after the attempts"
    );

    inbox.stop().await;
}

#[derive(Default)]
struct Receiver {
    status: AtomicU16,
    received: Mutex<Vec<(HeaderMap, String)>>,
}

async fn receive(
    State(receiver): State<Arc<Receiver>>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    receiver.received.lock().unwrap().push((headers, body));
    StatusCode::from_u16(receiver.status.load(Ordering::SeqCst)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn http_deliveries_are_signed_and_a_refusal_is_final() {
    let receiver = Arc::new(Receiver {
        status: AtomicU16::new(204),
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/hook", post(receive))
        .with_state(receiver.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let inbox = Inbox::start("").await;
    let client = inbox.client();
    let message = client
        .publish(&PublishRequest {
            title: "hook".into(),
            subscribers: vec![Address::new(AddressKind::Http, &url)],
            ..Default::default()
        })
        .await
        .unwrap();
    inbox.delivered(&message.id, 1).await;
    {
        let received = receiver.received.lock().unwrap();
        let (headers, body) = &received[0];
        let header = |name: &str| headers.get(name).unwrap().to_str().unwrap().to_owned();
        let timestamp = header("x-hc-inbox-timestamp");
        assert_eq!(
            header("x-hc-inbox-signature"),
            signature(SECRET, &timestamp, body)
        );
        assert_eq!(header("x-hc-inbox-message"), message.id);
        assert_eq!(header("content-type"), "application/json");
        assert_eq!(
            serde_json::from_str::<Message>(body).unwrap().id,
            message.id
        );
    }

    receiver.status.store(400, Ordering::SeqCst);
    let refused = client
        .publish(&PublishRequest {
            title: "refused".into(),
            subscribers: vec![Address::new(AddressKind::Http, &url)],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        inbox.delivered(&refused.id, 1).await,
        [(format!("http:{url}"), false, false, 1, false)]
    );

    inbox.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_delivery_survives_a_restart() {
    let inbox = Inbox::start("").await;
    inbox.fail("hc", 1);
    let message = inbox
        .client()
        .publish(&PublishRequest {
            title: "later".into(),
            subscribers: vec![Address::new(AddressKind::Hc, "t5")],
            ..Default::default()
        })
        .await
        .unwrap();
    inbox.delivered(&message.id, 1).await;
    let dir = inbox.stop().await;

    let inbox = Inbox::start_in(dir, "").await;
    assert_eq!(
        inbox.delivered(&message.id, 2).await,
        [
            ("hc:t5".into(), false, false, 1, true),
            ("hc:t5".into(), false, true, 2, false),
        ]
    );
    inbox.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forwarding_patch_delivers_to_the_added_subscriber() {
    use hc_inbox_proto::{Op, PatchRequest};

    let inbox = Inbox::start(TRIAGE_RULE).await;
    let client = inbox.client();
    let message = client
        .publish(&PublishRequest {
            title: "Look at this".into(),
            body: "Original body".into(),
            subscribers: vec![Address::user()],
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(message.status, Status::Pending);

    let forwarded = client
        .patch(
            &message.id,
            &PatchRequest {
                if_version: message.version,
                ops: vec![Op::Forward {
                    to: vec![Address::new(AddressKind::Hc, "t7")],
                    note: Some("  Please investigate.  ".into()),
                }],
            },
        )
        .await
        .unwrap();
    let calls = inbox.wait_for_calls("hc", 1).await;
    assert_eq!(calls[0].args[..4], ["send", "--json", "--", "t7"]);
    let line = calls[0].args[4].strip_prefix(INBOX_PREFIX).unwrap();
    let sent: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(sent["id"], message.id);
    assert_eq!(sent["version"], forwarded.version);
    assert_eq!(sent["status"], "pending");
    assert_eq!(sent["forwarded"], true);
    assert_eq!(sent["body"], "Original body\n\nPlease investigate.");
    assert_eq!(forwarded.body, "Original body");
    assert_eq!(forwarded.status, Status::Pending);
    assert_eq!(
        inbox.delivered(&message.id, 1).await,
        [("hc:t7".into(), false, true, 1, false)]
    );

    client
        .patch(
            &message.id,
            &PatchRequest {
                if_version: forwarded.version,
                ops: vec![
                    Op::AddSubscriber(Address::new(AddressKind::Bot, "notes")),
                    Op::SetStatus(Status::Pending),
                ],
            },
        )
        .await
        .unwrap();
    sleep(Duration::from_millis(300)).await;
    assert!(
        inbox.calls("hc-bot").is_empty(),
        "adding a subscriber without forwarding delivers nothing"
    );
    inbox.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_message_is_typed_without_its_payload() {
    let inbox = Inbox::start("").await;
    let payload = format!(r#"{{"blob":"{}"}}"#, "x".repeat(200 * 1024));
    let message = inbox
        .client()
        .publish(&PublishRequest {
            title: "big".into(),
            subscribers: vec![Address::new(AddressKind::Hc, "t5")],
            payload: Some(hc_inbox_proto::Payload::from_json(payload).unwrap()),
            ..Default::default()
        })
        .await
        .unwrap();
    let calls = inbox.wait_for_calls("hc", 1).await;
    let line = calls[0].args[4].strip_prefix(INBOX_PREFIX).unwrap();
    assert!(line.len() < 20 * 1024, "{} bytes typed", line.len());
    let typed: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(typed["id"], message.id.as_str());
    assert_eq!(typed["truncated"], true);
    assert!(typed.get("payload").is_none());
    inbox.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_fails_the_delivery_and_is_not_followed() {
    let followed = Arc::new(Receiver {
        status: AtomicU16::new(200),
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new()
        .route(
            "/moved",
            post(|| async {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/elsewhere")],
                )
            }),
        )
        .route(
            "/gone",
            post(|| async {
                (
                    StatusCode::FOUND,
                    [(axum::http::header::LOCATION, "/elsewhere")],
                )
            }),
        )
        .route("/elsewhere", post(receive).get(receive))
        .with_state(followed.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let inbox = Inbox::start("").await;
    for path in ["moved", "gone"] {
        let url = format!("{base}/{path}");
        let message = inbox
            .client()
            .publish(&PublishRequest {
                title: path.into(),
                subscribers: vec![Address::new(AddressKind::Http, &url)],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            inbox.delivered(&message.id, 1).await,
            [(format!("http:{url}"), false, false, 1, false)],
            "a redirect is a failure, and final"
        );
    }
    sleep(Duration::from_millis(200)).await;
    assert!(
        followed.received.lock().unwrap().is_empty(),
        "the redirect's destination is never contacted"
    );
    inbox.stop().await;
}

/// An old client's `publish --to user` sends `recipients`. Dropping the key would leave the message without
/// subscribers, so a catch-all rule would deliver it to the bot.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_with_the_old_recipients_key_is_refused_and_routes_nowhere() {
    let inbox = Inbox::start(
        r#"
[[forward]]
name = "everything"
to = "bot:triage"
"#,
    )
    .await;
    let body = r#"{"title":"old client","recipients":[{"kind":"user"}]}"#;
    let response = raw_unix(
        &inbox.socket,
        &format!(
            "POST /v1/messages HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ),
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(
        response.contains("unknown field `recipients`"),
        "{response}"
    );

    let response = raw_unix(
        &inbox.socket,
        "GET /v1/messages?recipient=user HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 400"), "{response}");
    assert!(response.contains("unknown field `recipient`"), "{response}");

    let client = inbox.client();
    assert!(client.list(&Default::default()).await.unwrap().is_empty());
    sleep(Duration::from_millis(300)).await;
    assert!(inbox.calls("hc-bot").is_empty(), "nothing was delivered");

    let routed = client
        .publish(&PublishRequest {
            title: "no subscribers".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        routed.subscribers,
        [Address::new(AddressKind::Bot, "triage")]
    );
    inbox.wait_for_calls("hc-bot", 1).await;
    inbox.stop().await;
}

async fn raw_unix(socket: &Path, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}
