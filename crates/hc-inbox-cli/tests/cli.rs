use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use hc_inbox_proto::{Client, Endpoint, Event, Message, Resolution, ReviewRequest, Status};
use hc_inbox_server::{Config, Server};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::timeout;

struct TestServer {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
}

impl TestServer {
    async fn start() -> Self {
        let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
        let config = Config {
            socket: Some(dir.path().join("s.sock")),
            db: Some(dir.path().join("inbox.redb")),
            listen: None,
            token_env: None,
            token_file: None,
        };
        let server = Server::bind(&config).await.unwrap();
        let socket = server.socket_path().to_path_buf();
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            _dir: dir,
            socket,
            stop: Some(stop),
        }
    }

    fn client(&self) -> Client {
        Client::new(Endpoint::Unix(self.socket.clone()))
    }

    fn command(&self, args: &[&str]) -> Command {
        command(&self.socket, args)
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap()
    }

    /// Runs a command that must succeed and returns its stdout.
    async fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args).await;
        assert!(
            output.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    async fn message(&self, args: &[&str]) -> Message {
        serde_json::from_str(&self.ok(args).await).unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// The CLI with an environment that points only at `socket`, whatever the test runner has.
fn command(socket: &std::path::Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hc-inbox-cli"));
    command
        .args(args)
        .env("HC_INBOX_SOCKET", socket)
        .env("HC_TERMINAL_ID", "t12")
        .env_remove("HC_INBOX_URL")
        .env_remove("HC_INBOX_TOKEN")
        .stdin(Stdio::null());
    command
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_update_answer_and_reply() {
    let server = TestServer::start().await;

    let id = server
        .ok(&[
            "publish",
            "--title",
            "Deploy failed",
            "--body",
            "It broke.",
            "--to",
            "bot:triage",
            "--label",
            "ci",
            "--question",
            "Roll back?",
            "--choice",
            "Roll back",
            "--choice",
            "Wait",
            "--recommended",
            "Roll back",
            "--review-diff",
            "--base",
            "main",
        ])
        .await
        .trim()
        .to_string();
    assert!(id.starts_with("msg_"), "{id}");

    let published = server.message(&["show", &id, "--json"]).await;
    assert_eq!(published.source, "cli");
    assert_eq!(published.sender.as_ref().unwrap().to_string(), "hc:t12");
    assert_eq!(published.labels, ["ci"]);
    assert_eq!(published.questions[0].id, "q1");
    assert_eq!(published.questions[0].choices, ["Roll back", "Wait"]);
    match published.review.as_ref().unwrap() {
        ReviewRequest::Diff {
            repo,
            base,
            terminal,
            ..
        } => {
            assert_eq!(base.as_deref(), Some("main"));
            assert_eq!(terminal.as_deref(), Some("t12"));
            assert!(PathBuf::from(repo.as_ref().unwrap()).is_absolute());
        }
        other => panic!("{other:?}"),
    }

    let text = server.ok(&["show", &id]).await;
    assert!(text.contains("Deploy failed"), "{text}");
    assert!(text.contains("    - Roll back (recommended)"), "{text}");

    let updated = server
        .message(&[
            "update",
            &id,
            "--add-recipient",
            "user",
            "--add-question",
            "Tell the team?",
            "--status",
            "pending",
            "--json",
        ])
        .await;
    assert_eq!(updated.status, Status::Pending);
    assert_eq!(updated.version, published.version + 1);
    assert_eq!(updated.questions[1].id, "q2");
    assert!(updated.questions[1].choices.is_empty());

    let list = server.ok(&["list", "--status", "pending"]).await;
    assert!(
        list.contains(&id) && list.contains("Deploy failed"),
        "{list}"
    );
    let listed: Vec<Message> =
        serde_json::from_str(&server.ok(&["list", "--recipient", "user", "--json"]).await).unwrap();
    assert_eq!(listed.len(), 1);

    let line = server
        .ok(&[
            "answer",
            &id,
            "--question",
            "q1",
            "--choice",
            "Wait",
            "--note",
            "after 5pm",
            "--question",
            "q2",
            "--other",
            "yes",
            "--done",
        ])
        .await;
    assert_eq!(
        line,
        format!("{id} v{} done (answered)\n", updated.version + 1)
    );
    let answered = server.message(&["show", &id, "--json"]).await;
    assert_eq!(answered.resolution, Some(Resolution::Answered));
    assert_eq!(answered.answers[0].note.as_deref(), Some("after 5pm"));
    assert_eq!(answered.answers[1].other.as_deref(), Some("yes"));

    server
        .ok(&[
            "reply",
            &id,
            "--from",
            "bot:triage",
            "--text",
            "Waiting until 5pm.",
        ])
        .await;
    let replied = server.message(&["show", &id, "--json"]).await;
    let entry = serde_json::to_value(replied.history.last().unwrap()).unwrap();
    assert_eq!(entry["event"], "replied");
    assert_eq!(entry["reply"]["from"]["address"], "triage");
    assert_eq!(entry["reply"]["text"], "Waiting until 5pm.");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_version_fails_and_bad_requests_say_why() {
    let server = TestServer::start().await;
    let id = server
        .ok(&["publish", "--title", "T"])
        .await
        .trim()
        .to_string();
    server.ok(&["update", &id, "--add-label", "a"]).await;

    let stale = server
        .run(&["update", &id, "--if-version", "1", "--title", "U"])
        .await;
    assert_eq!(stale.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&stale.stderr);
    assert!(stderr.contains("409"), "{stderr}");

    let invalid = server
        .run(&["update", &id, "--resolution", "dismissed"])
        .await;
    assert_eq!(invalid.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&invalid.stderr);
    assert!(stderr.contains("needs status done"), "{stderr}");

    let usage = server
        .run(&["publish", "--choice", "a", "--title", "T"])
        .await;
    assert_eq!(usage.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&usage.stderr);
    assert!(
        stderr.contains("--choice must follow a --question"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_prints_matching_events_as_json_lines() {
    let server = TestServer::start().await;
    let id = server
        .ok(&["publish", "--title", "Old"])
        .await
        .trim()
        .to_string();
    server.ok(&["update", &id, "--status", "triage"]).await;

    let replayed = server
        .ok(&[
            "watch", "--after", "0", "--status", "triage", "--count", "1",
        ])
        .await;
    let event: Event = serde_json::from_str(replayed.trim()).unwrap();
    assert_eq!(event.change.event.name(), "updated");
    assert_eq!(event.message.id, id);
    assert_eq!(replayed.lines().count(), 1);

    let after = server.client().health().await.unwrap().last_seq;
    let mut child = server
        .command(&[
            "watch",
            "--after",
            &after.to_string(),
            "--source",
            "cli",
            "--count",
            "2",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let lines = tokio::task::spawn_blocking(move || {
        BufReader::new(stdout)
            .lines()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    });
    let first = server.ok(&["publish", "--title", "First"]).await;
    server
        .client()
        .publish(&hc_inbox_proto::PublishRequest {
            title: "not from the CLI".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    server
        .ok(&["update", first.trim(), "--title", "Renamed"])
        .await;

    let lines = timeout(Duration::from_secs(10), lines)
        .await
        .expect("watch prints two events and exits")
        .unwrap();
    assert!(child.wait().unwrap().success());
    let events: Vec<Value> = lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["change"]["event"], "created");
    assert_eq!(events[0]["message"]["title"], "First");
    assert_eq!(events[1]["change"]["event"], "updated");
    assert_eq!(events[1]["message"]["title"], "Renamed");
}

#[test]
fn skill_works_without_a_server() {
    let output = command(std::path::Path::new("/nonexistent/s.sock"), &["--skill"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let skill = String::from_utf8(output.stdout).unwrap();
    assert!(skill.starts_with("---\nname: hc-inbox\n"), "{skill}");

    let output = command(std::path::Path::new("/nonexistent/s.sock"), &["list"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("cannot connect"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn text_output_escapes_control_characters_and_json_keeps_them() {
    let server = TestServer::start().await;
    let title = "Deploy\u{1b}[2J failed";
    let id = server
        .ok(&["publish", "--title", title, "--body", "a\u{9b}b\nc"])
        .await
        .trim()
        .to_string();

    for args in [vec!["list"], vec!["show", id.as_str()]] {
        let text = server.ok(&args).await;
        assert!(!text.contains(['\u{1b}', '\u{9b}']), "{args:?}: {text:?}");
        assert!(text.contains("Deploy\\u{1b}[2J failed"), "{args:?}: {text}");
    }
    assert!(server.ok(&["show", &id]).await.contains("a\\u{9b}b\nc\n"));

    let raw = server.message(&["show", &id, "--json"]).await;
    assert_eq!(raw.title, title);
    assert_eq!(raw.body, "a\u{9b}b\nc");
}
