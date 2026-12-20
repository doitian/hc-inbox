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
            "s\nwhat\nq\nRoll back?\nRoll back, Wait\nf hc:t7\n",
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
    let newest = server.client().get(&ids[2]).await.unwrap();
    assert_eq!(newest.status, Status::Done);
    assert_eq!(newest.resolution, Some(Resolution::Forwarded));
    assert!(newest.subscribers.iter().any(|r| r.to_string() == "hc:t7"));

    let output = server.run_with_input(&["triage", "--json"], "d\n").await;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut values = serde_json::Deserializer::from_str(&stdout).into_iter::<Message>();
    assert_eq!(values.next().unwrap().unwrap().id, ids[0]);
    let dismissed = values.next().unwrap().unwrap();
    assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));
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

/// Other machines' servers through `--on`. The stub hc and ssh are shell scripts, so these run on
/// Unix only.
#[cfg(unix)]
mod machines {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;

    use super::*;

    /// An `hc` that knows the machines d7l (connected, its server at `remote`, reached with the
    /// stub `ssh` in `dir` at `you@d7l-host:2222`), box (the same, through a `--via` command), off
    /// (connected, but its hc can't run anything) and down (unreachable). The `ssh` runs the line
    /// here, as the real one would run it there: without this terminal's id, and with a shell's
    /// settings that point at no server and at another hc core. d7l's hc is the core of session
    /// `work`, box's the default one: hc run there without --on answers only when the command
    /// picks that core. hc's own environment there holds [`FAKE_TOKEN`]. Each
    /// `--on` run's arguments go to `calls`, after `-i ` when stdin came along, and so does what a
    /// shell script it runs prints.
    const FAKE_TOKEN: &str = "fake-token-6b1d0c";

    fn stub_hc(dir: &Path, remote: &Path) -> PathBuf {
        let path = dir.join("hc");
        let cli_dir = Path::new(env!("CARGO_BIN_EXE_hc-inbox-cli"))
            .parent()
            .unwrap();
        let env = format!(
            "PATH='{}':'{}':/usr/bin:/bin HC_INBOX_SOCKET='{}' HC_INBOX_TOKEN={FAKE_TOKEN} HC_TERMINAL_ID=",
            dir.display(),
            cli_dir.display(),
            remote.display()
        );
        let log = dir.join("calls");
        let ssh = dir.join("ssh");
        let hc = format!(
            r#"#!/bin/sh
case "$1" in
machine)
  printf '%s\n' '{{"machines":[{{"name":"d7l","state":"connected","target":"you@d7l-host:2222","via":false,"session":"work"}},{{"name":"box","state":"connected","target":"{ssh} -T via-host","via":true}},{{"name":"off","state":"connected","target":"off","via":false}},{{"name":"down","state":"unreachable","why":"ssh timed out","target":"down","via":false}}]}}'
  ;;
exec)
  shift
  machine=
  if [ "$1" = --on ]; then machine=$2; shift 2; fi
  [ "$1" = --timeout ] && shift 2
  input=
  if [ "$1" = -i ]; then shift; input='-i '; else exec < /dev/null; fi
  [ "$1" = -- ] && shift
  if [ "$machine" = off ]; then
    echo '{{"error":{{"hint":"","kind":"unreachable","message":"cannot reach off"}}}}' >&2
    exit 4
  fi
  unset HC_INBOX_URL
  if [ -z "$machine" ]; then
    if [ "${{HC_SESSION-}}" != "$STUB_CORE" ] || [ "${{HC_SOCKET+set}}" ]; then
      echo '{{"error":{{"hint":"","kind":"unavailable","message":"no core at '"${{HC_SOCKET:-${{HC_SESSION:-default}}.sock}}"'"}}}}' >&2
      exit 3
    fi
    {env} exec "$@"
  fi
  echo "$input$@" >> '{log}'
  if [ "$1" = sh ]; then
    out=$({env} "$@") || exit $?
    printf '%s\n' "$out" | tee -a '{log}'
    exit 0
  fi
  {env} exec "$@"
  ;;
*) exit 9 ;;
esac
"#,
            ssh = ssh.display(),
            log = log.display(),
        );
        // Like sshd, it runs the line in a process group of its own, whose leader's pid goes to
        // `remote.pid`, so it ends with the caller only if it notices stdin close.
        let ssh_script = format!(
            r#"#!/bin/sh
echo "ssh $*" >> '{log}'
case "$*" in *d7l-host*) STUB_CORE=work ;; *) STUB_CORE= ;; esac
export STUB_CORE
for line; do :; done
case "$line" in *HC_INBOX_ENDS_WITH_STDIN=1*) input= ;; *) input='-i ' ;; esac
eval "set -- $line"
skip=0
unset=
for word; do
  if [ "$unset" ]; then unset=; skip=$((skip + 1)); continue; fi
  case "$word" in
  env | *=*) skip=$((skip + 1)) ;;
  -u) unset=1; skip=$((skip + 1)) ;;
  *) break ;;
  esac
done
i=0
shown=
for word; do
  i=$((i + 1))
  [ $i -le $skip ] && continue
  if [ -z "$shown" ]; then shown=$(basename "$word"); else shown="$shown $word"; fi
done
echo "$input$shown" >> '{log}'
PATH='{cli_dir}':/usr/bin:/bin HC_TERMINAL_ID= HC_INBOX_URL=http://127.0.0.1:9 \
  HC_INBOX_SOCKET=/nonexistent/server.sock HC_SESSION=other HC_SOCKET=/nonexistent/hc.sock \
  exec perl -e \
  'setpgrp(0, 0); open my $f, ">", shift or die; print $f $$; close $f; exec @ARGV or die' \
  '{pid}' "$@"
"#,
            log = log.display(),
            cli_dir = cli_dir.display(),
            pid = dir.join("remote.pid").display(),
        );
        for (file, script) in [(&path, hc), (&ssh, ssh_script)] {
            std::fs::write(file, script).unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    struct TwoMachines {
        local: TestServer,
        remote: TestServer,
        dir: tempfile::TempDir,
        hc: PathBuf,
    }

    impl TwoMachines {
        async fn start() -> Self {
            let local = TestServer::start().await;
            let remote = TestServer::start().await;
            let dir = tempfile::Builder::new().prefix("hcm").tempdir().unwrap();
            let hc = stub_hc(dir.path(), &remote.socket);
            Self {
                local,
                remote,
                dir,
                hc,
            }
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut command = self.local.command(args);
            command
                .env("HC_INBOX_HC", &self.hc)
                .env("HC_INBOX_SSH", self.dir.path().join("ssh"));
            command
        }

        async fn run(&self, args: &[&str], input: Option<&str>) -> Output {
            let mut command = self.command(args);
            let input = input.map(str::to_owned);
            tokio::task::spawn_blocking(move || {
                command
                    .stdin(if input.is_some() {
                        Stdio::piped()
                    } else {
                        Stdio::null()
                    })
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = command.spawn().unwrap();
                if let Some(input) = input {
                    child
                        .stdin
                        .take()
                        .unwrap()
                        .write_all(input.as_bytes())
                        .unwrap();
                }
                child.wait_with_output().unwrap()
            })
            .await
            .unwrap()
        }

        async fn ok(&self, args: &[&str]) -> String {
            let output = self.run(args, None).await;
            assert!(
                output.status.success(),
                "{args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        }

        async fn fails(&self, args: &[&str]) -> String {
            let output = self.run(args, None).await;
            assert!(!output.status.success(), "{args:?} succeeded");
            String::from_utf8(output.stderr).unwrap()
        }

        fn calls(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default()
        }

        fn machine_client(&self) -> Client {
            Client::new(Endpoint::Machine {
                hc: self.hc.clone(),
                name: "d7l".into(),
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn on_another_machine_the_command_runs_there() {
        let machines = TwoMachines::start().await;
        let output = machines
            .run(
                &["--on", "d7l", "publish", "--title", "There", "--body", "-"],
                Some("piped here, read there"),
            )
            .await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let id = String::from_utf8(output.stdout).unwrap().trim().to_string();
        let message = machines.remote.client().get(&id).await.unwrap();
        assert_eq!(
            message.body, "piped here, read there",
            "it went to the server hc there names, not the shell's"
        );
        let calls = machines.calls();
        assert!(
            calls.contains(&format!("{}\n", machines.dir.path().join("hc").display())),
            "{calls}"
        );
        assert!(
            !calls.contains(FAKE_TOKEN),
            "no token in a command or discovery: {calls}"
        );
        assert_eq!(message.sender, None, "$HC_TERMINAL_ID stays here");
        assert_eq!(
            machines.local.client().get(&id).await.unwrap_err().status(),
            Some(404)
        );
        assert!(
            machines
                .calls()
                .contains("hc-inbox-cli publish --title There --body -"),
            "{}",
            machines.calls()
        );

        let listed: Vec<Message> =
            serde_json::from_str(&machines.ok(&["list", "--on=d7l", "--json"]).await).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(!machines.calls().contains("--on"), "{}", machines.calls());
        assert!(
            machines.calls().contains("ssh -T -p 2222 you@d7l-host '"),
            "{}",
            machines.calls()
        );
        let via: Vec<Message> =
            serde_json::from_str(&machines.ok(&["--on", "box", "list", "--json"]).await).unwrap();
        assert_eq!(via.len(), 1, "a --via machine runs it through its command");
        assert!(
            machines.calls().contains("ssh -T via-host '"),
            "{}",
            machines.calls()
        );
        assert!(
            machines
                .ok(&["--on", "local", "list"])
                .await
                .contains("No messages")
        );

        let missing = machines
            .run(&["--on", "d7l", "show", "msg_nope"], None)
            .await;
        assert_eq!(missing.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(stderr.contains("404"), "its own error comes back: {stderr}");

        for (args, input) in [
            (&["publish", "--title", "b", "--body=-"][..], "a body"),
            (
                &["publish", "--title", "p", "--payload=-"][..],
                r#"{"n":1}"#,
            ),
            (&["reply", &id, "--from", "user", "--text=-"][..], "a reply"),
        ] {
            let output = machines
                .run(&[&["--on", "d7l"][..], args].concat(), Some(input))
                .await;
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let last = machines.calls().lines().last().unwrap().to_string();
            assert!(last.starts_with("-i hc-inbox-cli"), "{args:?}: {last}");
        }
        let replied = machines.remote.client().get(&id).await.unwrap();
        assert!(
            serde_json::to_string(&replied.history)
                .unwrap()
                .contains("a reply"),
            "{replied:?}"
        );
        machines
            .ok(&[
                "--on",
                "d7l",
                "publish",
                "--title",
                "-",
                "--body",
                "dash title",
            ])
            .await;
        let last = machines.calls().lines().last().unwrap().to_string();
        assert!(last.starts_with("hc-inbox-cli publish --title -"), "{last}");

        machines
            .fails(&["--on", "d7l", "show", "--", "--on=literal"])
            .await;
        let last = machines.calls().lines().last().unwrap().to_string();
        assert_eq!(last, "hc-inbox-cli show -- --on=literal");

        let triage = machines.run(&["--on", "d7l", "triage"], Some("x\n")).await;
        assert!(
            triage.status.success(),
            "{}",
            String::from_utf8_lossy(&triage.stderr)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn on_takes_one_reachable_machine() {
        let machines = TwoMachines::start().await;
        let twice = machines
            .fails(&["--on", "d7l", "list", "--on", "other"])
            .await;
        assert!(twice.contains("given 2 times"), "{twice}");
        for (on, error) in [
            ("local,d7l", "--on takes one machine"),
            ("!local", "--on takes one machine"),
            ("nope", "unknown machine \"nope\""),
            ("down", "is unreachable: ssh timed out"),
            ("off", "cannot find hc-inbox-cli on off: cannot reach off"),
        ] {
            let stderr = machines.fails(&["--on", on, "list"]).await;
            assert!(stderr.contains(error), "{on}: {stderr}");
        }
    }

    /// hc-inbox-tui --on reaches another machine's server through `hc-inbox-cli api` there.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_machines_api_answers_through_hc_exec() {
        let machines = TwoMachines::start().await;
        let client = machines.machine_client();
        let published = client
            .publish(&hc_inbox_proto::PublishRequest {
                title: "There".into(),
                payload: Some(
                    hc_inbox_proto::Payload::from_json(r#"{"n":12345678901234567890.5}"#).unwrap(),
                ),
                ..Default::default()
            })
            .await
            .unwrap();
        let read = machines.remote.client().get(&published.id).await.unwrap();
        assert!(
            read.payload
                .unwrap()
                .get()
                .contains("12345678901234567890.5")
        );
        assert!(
            machines
                .calls()
                .contains("api call --input POST /v1/messages")
        );

        machines
            .remote
            .client()
            .patch(
                &published.id,
                &hc_inbox_proto::PatchRequest {
                    if_version: 1,
                    ops: vec![hc_inbox_proto::Op::AddLabel("meanwhile".into())],
                },
            )
            .await
            .unwrap();
        let stale = client
            .patch(
                &published.id,
                &hc_inbox_proto::PatchRequest {
                    if_version: 1,
                    ops: vec![hc_inbox_proto::Op::SetTitle("x".into())],
                },
            )
            .await
            .unwrap_err();
        assert!(stale.is_conflict(), "{stale}");
        assert_eq!(stale.current().unwrap().version, 2);

        let mut events = client.events(None).await.unwrap();
        let later = tokio::spawn({
            let remote = machines.remote.client();
            async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                remote
                    .publish(&hc_inbox_proto::PublishRequest {
                        title: "Later".into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap()
            }
        });
        let event = timeout(Duration::from_secs(20), events.next())
            .await
            .expect("the poll returns the new event")
            .unwrap()
            .unwrap();
        assert_eq!(event.message.id, later.await.unwrap().id);

        let down = Client::new(Endpoint::Machine {
            hc: stub_hc(machines.dir.path(), &machines.dir.path().join("none.sock")),
            name: "d7l".into(),
        });
        let err = down.events(Some(0)).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot reach the hc-inbox server on d7l"),
            "{err}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_machines_output_streams_while_it_runs() {
        let machines = TwoMachines::start().await;
        let message = machines
            .remote
            .client()
            .publish(&hc_inbox_proto::PublishRequest {
                title: "Live".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut child = machines
            .command(&["--on", "d7l", "watch", "--after", "0"])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let first = tokio::task::spawn_blocking(move || {
            BufReader::new(stdout).lines().next().unwrap().unwrap()
        });
        let line = timeout(Duration::from_secs(10), first)
            .await
            .expect("the first event arrives while the watch runs")
            .unwrap();
        let event: Event = serde_json::from_str(&line).unwrap();
        assert_eq!(event.message.id, message.id);
        assert!(
            child.try_wait().unwrap().is_none(),
            "the watch there is still running"
        );

        // As ctrl-c would: the ssh and this one end, and the watch there notices.
        let remote = std::fs::read_to_string(machines.dir.path().join("remote.pid")).unwrap();
        Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .status()
            .unwrap();
        child.wait().unwrap();
        let alive = || {
            Command::new("kill")
                .args(["-0", remote.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while alive() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the watch there outlived the one here"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}
