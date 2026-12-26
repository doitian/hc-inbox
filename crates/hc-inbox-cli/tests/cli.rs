use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use hc_inbox_proto::{
    Client, Endpoint, Event, Message, PublishRequest, Resolution, ReviewRequest, Status,
};
use hc_inbox_server::{Config, DeliveryTiming, Server, store::MAX_LIST_LIMIT};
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
        Self::start_with(|_, _| {}).await
    }

    /// `configure` adjusts the configuration, given the server's folder; by default hc and hc-bot are programs that
    /// fail, so no test types into a real terminal.
    async fn start_with(configure: impl FnOnce(&mut Config, &Path)) -> Self {
        let dir = tempfile::Builder::new().prefix("hci").tempdir().unwrap();
        let mut config = Config {
            socket: Some(socket_in(dir.path())),
            db: Some(dir.path().join("inbox.redb")),
            hc: Some("/usr/bin/false".into()),
            hc_bot: Some("/usr/bin/false".into()),
            ..Default::default()
        };
        configure(&mut config, dir.path());
        let mut server = Server::bind(&config).await.unwrap();
        server.set_delivery_timing(DeliveryTiming {
            backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(400),
            attempts: 3,
            timeout: Duration::from_secs(20),
        });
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
        Client::new(Endpoint::Local(self.socket.clone()))
    }

    fn command(&self, args: &[&str]) -> Command {
        command(&self.socket, args)
    }

    /// Runs a command with `input` on its stdin.
    async fn run_with_input(&self, args: &[&str], input: &str) -> Output {
        let mut command = self.command(args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let input = input.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut child = command.spawn().unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        })
        .await
        .unwrap()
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

/// `s.sock` in `dir`, or on Windows a pipe named after it.
fn socket_in(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_str().unwrap();
        PathBuf::from(format!(r"\\.\pipe\hc-inbox-test-{name}"))
    } else {
        dir.join("s.sock")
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
            assert_eq!(terminal, &None);
            assert!(PathBuf::from(repo.as_ref().unwrap()).is_absolute());
        }
        other => panic!("{other:?}"),
    }

    let socket = server.socket.clone();
    let outside_hc = tokio::task::spawn_blocking(move || {
        command(
            &socket,
            &["publish", "--title", "Outside hc", "--review-diff"],
        )
        .env_remove("HC_TERMINAL_ID")
        .output()
        .unwrap()
    })
    .await
    .unwrap();
    assert!(outside_hc.status.success(), "{outside_hc:?}");
    let outside_id = String::from_utf8_lossy(&outside_hc.stdout)
        .trim()
        .to_string();
    let outside = server.message(&["show", &outside_id, "--json"]).await;
    assert_eq!(outside.sender, None);
    assert!(matches!(
        outside.review,
        Some(ReviewRequest::Diff {
            repo: Some(_),
            uncommitted: true,
            terminal: None,
            ..
        })
    ));

    let text = server.ok(&["show", &id]).await;
    assert!(text.contains("Deploy failed"), "{text}");
    assert!(text.contains("    1. Roll back (recommended)"), "{text}");

    let updated = server
        .message(&[
            "update",
            &id,
            "--add-subscriber",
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
        serde_json::from_str(&server.ok(&["list", "--subscriber", "user", "--json"]).await)
            .unwrap();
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
    let entry = replied
        .history
        .iter()
        .rev()
        .find(|entry| entry.event.name() == "replied")
        .expect("a replied entry; delivery records may follow it");
    let entry = serde_json::to_value(entry).unwrap();
    assert_eq!(entry["event"], "replied");
    assert_eq!(entry["reply"]["from"]["address"], "triage");
    assert_eq!(entry["reply"]["text"], "Waiting until 5pm.");

    let asked = server
        .ok(&["publish", "--title", "Ship it?", "--to", "user"])
        .await
        .trim()
        .to_string();
    let line = server.ok(&["answer", &asked, "--dismiss"]).await;
    assert_eq!(line, format!("{asked} v2 done (dismissed)\n"));
    let shown = server.ok(&["show", &asked]).await;
    assert!(shown.contains("answered  [] (dismissed)"), "{shown}");
    let both = server.run(&["answer", &asked, "--dismiss", "--done"]).await;
    assert_eq!(both.status.code(), Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn count_tracks_status_changes() {
    let server = TestServer::start().await;
    let message = server
        .message(&[
            "publish", "--title", "Question", "--status", "triage", "--json",
        ])
        .await;
    let pending = ["count", "--status", "pending"];
    assert_eq!(server.ok(&pending).await, "0\n");
    assert_eq!(
        server.ok(&["count", "--status", "triage", "--json"]).await,
        "1\n"
    );

    server
        .ok(&["update", &message.id, "--status", "pending"])
        .await;
    assert_eq!(server.ok(&pending).await, "1\n");

    server.ok(&["answer", &message.id, "--dismiss"]).await;
    assert_eq!(server.ok(&pending).await, "0\n");
    assert_eq!(server.ok(&["count", "--status", "done"]).await, "1\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn count_exceeds_the_maximum_list_limit() {
    let server = TestServer::start().await;
    let client = server.client();
    let request = PublishRequest {
        title: "Pending".into(),
        status: Some(Status::Pending),
        ..Default::default()
    };
    let total = MAX_LIST_LIMIT + 1;
    for _ in 0..total {
        client.publish(&request).await.unwrap();
    }

    assert_eq!(
        server.ok(&["count", "--status", "pending"]).await,
        format!("{total}\n")
    );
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
    assert_eq!(event.event_name(), "updated");
    assert_eq!(event.message().unwrap().id, id);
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

#[tokio::test(flavor = "multi_thread")]
async fn markdown_output_for_list_and_show() {
    let server = TestServer::start().await;
    let id = server
        .ok(&[
            "publish",
            "--title",
            "Deploy | failed",
            "--body",
            "It **broke**.",
        ])
        .await
        .trim()
        .to_string();

    let list = server.ok(&["list", "--markdown"]).await;
    assert!(
        list.starts_with("| ID | Status | Updated | Source | Title |\n| --- |"),
        "{list}"
    );
    assert!(list.contains(&format!("| `{id}` | ")), "{list}");
    assert!(list.contains(" | Deploy \\| failed |\n"), "{list}");

    let show = server.ok(&["show", &id, "--markdown"]).await;
    assert!(show.starts_with("# Deploy | failed\n"), "{show}");
    assert!(show.contains("## Body\n\n> It **broke**.\n"), "{show}");

    let output = server.run(&["--json", "show", &id, "--markdown"]).await;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--markdown and --json"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn triage_works_through_the_waiting_messages() {
    let server = TestServer::start().await;
    let mut ids = Vec::new();
    for title in ["Oldest", "Middle", "Newest"] {
        let id = server
            .ok(&["publish", "--title", title, "--to", "bot:triage"])
            .await
            .trim()
            .to_string();
        ids.push(id);
    }
    let output = server
        .run_with_input(
            &["triage"],
            "s\nwhat\nq\nRoll back?\nRoll back, Wait\ny\nf hc:t7 Check the logs\n",
        )
        .await;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stdout.contains("Oldest"), "{stdout}");
    assert!(stderr.contains("unknown action \"what\""), "{stderr}");
    assert!(stderr.contains("Nothing left to triage."), "{stderr}");

    let oldest = server.client().get(&ids[0]).await.unwrap();
    assert_eq!(oldest.status, Status::Triage, "skipped");
    let middle = server.client().get(&ids[1]).await.unwrap();
    assert_eq!(middle.status, Status::Pending);
    assert_eq!(middle.questions[0].choices, ["Roll back", "Wait"]);
    assert!(middle.questions[0].multi);
    let newest = server.client().get(&ids[2]).await.unwrap();
    assert_eq!(newest.status, Status::Triage);
    assert_eq!(newest.resolution, None);
    assert!(newest.subscribers.iter().any(|r| r.to_string() == "hc:t7"));
    let history = serde_json::to_value(&newest.history).unwrap();
    assert!(
        history
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| { entry["ops"][0]["forward"]["note"] == "Check the logs" })
    );

    let output = server.run_with_input(&["triage", "--json"], "d\n").await;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut values = serde_json::Deserializer::from_str(&stdout).into_iter::<Message>();
    assert_eq!(values.next().unwrap().unwrap().id, ids[0]);
    let dismissed = values.next().unwrap().unwrap();
    assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));
}

#[tokio::test(flavor = "multi_thread")]
async fn forward_sends_a_done_message_with_a_note_from_stdin() {
    let server = TestServer::start().await;
    let message = server
        .message(&[
            "publish", "--title", "Deploy", "--body", "Original", "--status", "done", "--json",
        ])
        .await;
    let output = server
        .run_with_input(
            &[
                "forward",
                &message.id,
                "--to",
                "hc:t7",
                "--note",
                "-",
                "--json",
            ],
            "Check CI.\nThen check the logs.\n",
        )
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let forwarded: Message = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(forwarded.status, Status::Done);
    assert_eq!(forwarded.body, "Original");
    assert!(
        forwarded
            .subscribers
            .iter()
            .any(|to| to.to_string() == "hc:t7")
    );
    let history = serde_json::to_value(&forwarded.history).unwrap();
    assert_eq!(
        history[1]["ops"][0]["forward"]["note"],
        "Check CI.\nThen check the logs.\n"
    );
}

/// A triage bot end to end. Its fakes are shell scripts, so this runs on Unix only.
#[cfg(unix)]
mod bot {
    use std::os::unix::fs::PermissionsExt;

    use hc_inbox_server::config::{ForwardConfig, MatchConfig};

    use super::*;

    impl TestServer {
        async fn until_message(
            &self,
            id: &str,
            what: &str,
            check: impl Fn(&Message) -> bool,
        ) -> Message {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                let message = self.client().get(id).await.unwrap();
                if check(&message) {
                    return message;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {what}: {message:#?}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    /// Stands in for hc-bot running a triage agent: it logs each line it is sent, and acts on it with the real CLI. A
    /// message gets a question for the user, with the bot as a subscriber; a reply gets a reply of its own, which the
    /// server takes back to the message's original sender.
    const FAKE_BOT: &str = r#"#!/bin/sh
export HC_INBOX_SOCKET='@SOCKET@'
unset HC_TERMINAL_ID HC_INBOX_URL HC_INBOX_TOKEN
cli='@CLI@'
input=$(cat)
printf '%s\n' "$input" >> '@DIR@/bot.log'
case $input in
  *'"in_reply_to":'*)
    id=$(printf '%s' "$input" | sed -n 's/^{"in_reply_to":"\([^"]*\)".*/\1/p')
    exec "$cli" reply "$id" --from bot:triage --text "Rolled back."
    ;;
  *)
    id=$(printf '%s' "$input" | sed -n 's/^{"id":"\([^"]*\)","version":\([0-9]*\).*/\1/p')
    version=$(printf '%s' "$input" | sed -n 's/^{"id":"\([^"]*\)","version":\([0-9]*\).*/\2/p')
    exec "$cli" update "$id" --if-version "$version" --add-subscriber bot:triage \
      --add-question "Roll back?" --choice "Roll back" --choice "Wait" --status pending
    ;;
esac
"#;

    /// Logs what hc is asked to type into a terminal.
    const FAKE_HC: &str = r#"#!/bin/sh
printf '%s\n' "$5" >> '@DIR@/hc.log'
"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bot_triages_a_forwarded_message_and_the_answer_comes_back() {
        let server = TestServer::start_with(|config, dir| {
            let socket = dir.join("s.sock");
            for (name, script) in [("bot", FAKE_BOT), ("hc", FAKE_HC)] {
                let path = dir.join(name);
                let script = script
                    .replace("@SOCKET@", &socket.display().to_string())
                    .replace("@CLI@", env!("CARGO_BIN_EXE_hc-inbox-cli"))
                    .replace("@DIR@", &dir.display().to_string());
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            config.hc = Some(dir.join("hc"));
            config.hc_bot = Some(dir.join("bot"));
            config.forwards = vec![ForwardConfig {
                name: "ci".into(),
                when: MatchConfig {
                    label: Some("ci".into()),
                    status: Some(Status::New),
                    ..Default::default()
                },
                to: "bot:triage".into(),
                set_status: None,
            }];
        })
        .await;
        let dir = server.socket.parent().unwrap().to_path_buf();

        let id = server
            .ok(&["publish", "--title", "Deploy failed", "--label", "ci"])
            .await
            .trim()
            .to_string();
        let triaged = server
            .until_message(&id, "the bot's triage", |m| m.status == Status::Pending)
            .await;
        assert_eq!(triaged.questions[0].prompt, "Roll back?");
        assert!(
            triaged
                .subscribers
                .iter()
                .any(|r| r.to_string() == "bot:triage")
        );

        server
            .ok(&[
                "answer",
                &id,
                "--question",
                "q1",
                "--choice",
                "Roll back",
                "--done",
            ])
            .await;
        server
            .until_message(&id, "the bot's reply", |m| {
                m.history.iter().any(|e| e.event.name() == "replied")
            })
            .await;
        let typed = server
            .until_message(&id, "the reply delivered to the sender", |m| {
                m.history.iter().any(|e| {
                    matches!(&e.event, hc_inbox_proto::HistoryEvent::Delivered { to, ok: true, reply: true, .. }
                        if to.to_string() == "hc:t12")
                })
            })
            .await;
        assert_eq!(typed.status, Status::Done);

        let bot_log = std::fs::read_to_string(dir.join("bot.log")).unwrap();
        let lines: Vec<Value> = bot_log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines.len(),
            2,
            "the message, then the user's answer: {bot_log}"
        );
        assert_eq!(lines[0]["status"], "triage");
        assert_eq!(lines[1]["in_reply_to"], id.as_str());
        assert_eq!(lines[1]["original_sender"]["address"], "t12");
        assert_eq!(lines[1]["answers"][0]["selected"][0], "Roll back");
        assert_eq!(
            lines[1]["reply_to"],
            format!("hc-inbox-cli reply {id} --text …").as_str()
        );

        let hc_log = std::fs::read_to_string(dir.join("hc.log")).unwrap();
        let typed: Vec<Value> = hc_log
            .lines()
            .map(|line| {
                let line = line
                    .strip_prefix(hc_inbox_proto::terminal::INBOX_PREFIX)
                    .unwrap();
                serde_json::from_str(line).unwrap()
            })
            .collect();
        assert_eq!(
            typed.len(),
            2,
            "the user's answer, then the bot's reply: {hc_log}"
        );
        assert_eq!(
            typed[0], lines[1],
            "the sender hears the answer as the bot does"
        );
        assert_eq!(typed[0]["resolution"], "answered");
        assert_eq!(typed[1]["from"]["address"], "triage");
        assert_eq!(typed[1]["text"], "Rolled back.");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn count_waiting_and_wait_long_poll() {
    let server = TestServer::start().await;

    // Missing or conflicting flags exit with usage code 2.
    assert_eq!(
        server.command(&["count"]).output().unwrap().status.code(),
        Some(2)
    );
    assert_eq!(
        server
            .command(&["count", "--status", "pending", "--waiting"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );

    assert_eq!(server.ok(&["count", "--waiting"]).await.trim(), "0");

    let child = server
        .command(&["count", "--waiting", "--wait", "0", "--timeout", "5s"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let id = server
        .ok(&[
            "publish", "--to", "user", "--status", "pending", "--title", "Ping",
        ])
        .await
        .trim()
        .to_string();
    let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1");

    // Unchanged count returns current count after --timeout with exit 0.
    let timed = server
        .ok(&["count", "--waiting", "--wait", "1", "--timeout", "1s"])
        .await;
    assert_eq!(timed.trim(), "1");

    server.ok(&["answer", &id, "--dismiss"]).await;
    assert_eq!(server.ok(&["count", "--waiting"]).await.trim(), "0");
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_filters_by_event_and_times_out() {
    let server = TestServer::start().await;
    let id = server
        .ok(&[
            "publish", "--to", "user", "--status", "pending", "--title", "Review",
        ])
        .await
        .trim()
        .to_string();
    server.ok(&["update", &id, "--add-label", "docs"]).await;

    // Timed-out --count 1 exits non-zero when no matching event exists yet.
    let timed_out = server
        .command(&[
            "watch",
            "--message",
            &id,
            "--event",
            "replied,answered",
            "--after",
            "0",
            "--count",
            "1",
            "--timeout",
            "200ms",
        ])
        .output()
        .unwrap();
    assert!(!timed_out.status.success());

    server.ok(&["reply", &id, "--text", "LGTM with nit"]).await;
    let matched = server
        .ok(&[
            "watch",
            "--message",
            &id,
            "--event",
            "replied,answered",
            "--after",
            "0",
            "--count",
            "1",
            "--timeout",
            "5s",
        ])
        .await;
    let parsed: Event = serde_json::from_str(matched.trim()).unwrap();
    assert_eq!(parsed.event_name(), "replied");
    assert_eq!(parsed.message().unwrap().id, id);
}
