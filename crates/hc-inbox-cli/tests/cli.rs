use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use hc_inbox_proto::{Client, Endpoint, Event, Message, Resolution, ReviewRequest, Status};
use hc_inbox_server::config::{ForwardConfig, MatchConfig};
use hc_inbox_server::{Config, DeliveryTiming, Server};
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
            socket: Some(dir.path().join("s.sock")),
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
        Client::new(Endpoint::Unix(self.socket.clone()))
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
    let line = hc_log
        .trim()
        .strip_prefix(hc_inbox_proto::terminal::INBOX_PREFIX)
        .unwrap();
    let reply: Value = serde_json::from_str(line).unwrap();
    assert_eq!(reply["from"]["address"], "triage");
    assert_eq!(reply["text"], "Rolled back.");
}

/// An `hc` that knows the machines d7l (connected, its server at `remote`) and off
/// (unreachable), and runs `hc exec --on d7l` here, as the real one would run it there: without
/// this terminal's id, and with stdin only for `-i`.
fn stub_hc(dir: &Path, remote: &Path) -> PathBuf {
    let path = dir.join("hc");
    let cli_dir = Path::new(env!("CARGO_BIN_EXE_hc-inbox-cli"))
        .parent()
        .unwrap();
    let script = format!(
        r#"#!/bin/sh
case "$1" in
machine)
  printf '%s\n' '{{"machines":[{{"name":"d7l","state":"connected"}},{{"name":"off","state":"unreachable","why":"ssh timed out"}}]}}'
  ;;
exec)
  shift
  [ "$1" = --on ] || exit 9
  machine=$2
  shift 2
  [ "$1" = --timeout ] && shift 2
  if [ "$1" = -i ]; then shift; else exec < /dev/null; fi
  [ "$1" = -- ] && shift
  [ "$machine" = d7l ] || {{ echo "cannot reach $machine" >&2; exit 1; }}
  echo "$@" >> '{log}'
  PATH='{cli_dir}':/usr/bin:/bin HC_INBOX_SOCKET='{remote}' HC_TERMINAL_ID= exec "$@"
  ;;
*) exit 9 ;;
esac
"#,
        log = dir.join("calls").display(),
        cli_dir = cli_dir.display(),
        remote = remote.display(),
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
        command.env("HC_INBOX_HC", &self.hc);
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
}

#[tokio::test(flavor = "multi_thread")]
async fn on_another_machine_every_command_goes_to_its_server() {
    let machines = TwoMachines::start().await;
    let output = machines
        .run(
            &[
                "--on",
                "d7l",
                "publish",
                "--title",
                "There",
                "--body",
                "-",
                "--question",
                "Go?",
                "--choice",
                "Yes",
                "--choice",
                "No",
            ],
            Some("read here, sent there"),
        )
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let id = String::from_utf8(output.stdout).unwrap().trim().to_string();
    let message = machines.remote.client().get(&id).await.unwrap();
    assert_eq!(message.body, "read here, sent there");
    assert_eq!(
        message.sender, None,
        "a terminal here can't get replies there"
    );
    assert_eq!(
        machines.local.client().get(&id).await.unwrap_err().status(),
        Some(404)
    );
    assert!(
        machines
            .calls()
            .contains("api call --input POST /v1/messages")
    );

    let listed: Vec<Message> =
        serde_json::from_str(&machines.ok(&["list", "--on", "d7l", "--json"]).await).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(
        machines
            .ok(&["show", &id, "--on=d7l"])
            .await
            .contains("There")
    );

    machines
        .remote
        .client()
        .patch(
            &id,
            &hc_inbox_proto::PatchRequest {
                if_version: 1,
                ops: vec![hc_inbox_proto::Op::AddLabel("meanwhile".into())],
            },
        )
        .await
        .unwrap();
    let stale = machines
        .fails(&[
            "--on",
            "d7l",
            "update",
            &id,
            "--if-version",
            "1",
            "--title",
            "x",
        ])
        .await;
    assert!(stale.contains("409"), "{stale}");
    machines
        .ok(&["--on", "d7l", "update", &id, "--title", "Renamed"])
        .await;
    let answered: Message = serde_json::from_str(
        &machines
            .ok(&[
                "--on",
                "d7l",
                "answer",
                &id,
                "--question",
                "q1",
                "--choice",
                "Yes",
                "--done",
                "--json",
            ])
            .await,
    )
    .unwrap();
    assert_eq!(answered.status, Status::Done);
    assert_eq!(answered.title, "Renamed");

    let review = machines
        .fails(&[
            "--on",
            "d7l",
            "publish",
            "--title",
            "R",
            "--review-file",
            "/plan.md",
        ])
        .await;
    assert!(review.contains("review request"), "{review}");

    let reply = machines
        .fails(&["--on", "d7l", "reply", &id, "--text", "hi"])
        .await;
    assert!(reply.contains("give --from"), "{reply}");
    let replied: Message = serde_json::from_str(
        &machines
            .ok(&[
                "--on", "d7l", "reply", &id, "--text", "hi", "--from", "user", "--json",
            ])
            .await,
    )
    .unwrap();
    assert_eq!(replied.version, answered.version + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_whose_server_is_down_fails_at_once() {
    let local = TestServer::start().await;
    let dir = tempfile::Builder::new().prefix("hcm").tempdir().unwrap();
    let hc = stub_hc(dir.path(), &dir.path().join("none.sock"));
    let run = |args: &'static [&'static str]| {
        let mut command = local.command(args);
        command.env("HC_INBOX_HC", &hc);
        tokio::task::spawn_blocking(move || command.output().unwrap())
    };
    for args in [
        &["--on", "d7l", "watch", "--after", "0", "--count", "1"][..],
        &["--on", "d7l", "list"][..],
    ] {
        let output = timeout(Duration::from_secs(20), run(args))
            .await
            .expect("it fails rather than waits")
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("cannot reach the hc-inbox server on d7l"),
            "{stderr}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn several_machines_merge_lists_and_find_each_message() {
    let machines = TwoMachines::start().await;
    let here = machines.local.client();
    let there = machines.remote.client();
    let request = |title: &str| hc_inbox_proto::PublishRequest {
        title: title.into(),
        ..Default::default()
    };
    let old = here.publish(&request("Here")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let new = there.publish(&request("There")).await.unwrap();

    let both = ["--on", "local,d7l"];
    let text = machines.ok(&[&both[..], &["list"]].concat()).await;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with("d7l    msg_"), "{text}");
    assert!(lines[1].starts_with("local  msg_"), "{text}");
    let json: Vec<Value> = serde_json::from_str(
        &machines
            .ok(&[&both[..], &["list", "--json"]].concat())
            .await,
    )
    .unwrap();
    assert_eq!(json[0]["machine"], "d7l");
    assert_eq!(json[0]["id"], new.id.as_str());
    assert_eq!(json[1]["machine"], "local");
    let limited = machines
        .ok(&[&both[..], &["list", "--limit", "1"]].concat())
        .await;
    assert_eq!(limited.lines().count(), 1, "{limited}");
    let markdown = machines
        .ok(&[&both[..], &["list", "--markdown"]].concat())
        .await;
    assert!(markdown.starts_with("| Machine | ID |"), "{markdown}");

    for (id, title) in [(&old.id, "Here"), (&new.id, "There")] {
        let shown = machines.ok(&[&both[..], &["show", id]].concat()).await;
        assert!(shown.contains(title), "{shown}");
    }
    machines
        .ok(&[&both[..], &["update", &new.id, "--add-label", "x"]].concat())
        .await;
    assert_eq!(there.get(&new.id).await.unwrap().labels, ["x"]);
    let missing = machines
        .fails(&[&both[..], &["show", "msg_nope"]].concat())
        .await;
    assert!(
        missing.contains("no message msg_nope on local, d7l"),
        "{missing}"
    );
    let publish = machines
        .fails(&[&both[..], &["publish", "--title", "t"]].concat())
        .await;
    assert!(
        publish.contains("publish works on one machine"),
        "{publish}"
    );

    let excluded = machines
        .ok(&["--on", "local,d7l", "--on", "!local", "list"])
        .await;
    assert_eq!(excluded.lines().count(), 1, "{excluded}");
    let connected = machines.ok(&["--on", "!local", "list"]).await;
    assert_eq!(
        connected, excluded,
        "leaving out alone starts from every connected machine"
    );

    let replied: Message = serde_json::from_str(
        &machines
            .ok(&[&both[..], &["reply", &old.id, "--text", "here", "--json"]].concat())
            .await,
    )
    .unwrap();
    let from = replied.history.last().unwrap();
    assert!(
        serde_json::to_string(from).unwrap().contains("t12"),
        "a local message's reply is still from this terminal: {from:?}"
    );
    let unknown = machines.fails(&["--on", "nope", "list"]).await;
    assert!(unknown.contains("unknown machine \"nope\""), "{unknown}");
    let off = machines.fails(&["--on", "off", "list"]).await;
    assert!(off.contains("is unreachable: ssh timed out"), "{off}");
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_follows_another_machine_by_polling() {
    let machines = TwoMachines::start().await;
    let here = machines.local.client();
    let there = machines.remote.client();
    let request = |title: &str| hc_inbox_proto::PublishRequest {
        title: title.into(),
        ..Default::default()
    };
    here.publish(&request("Here")).await.unwrap();
    there.publish(&request("There")).await.unwrap();
    let replayed = machines
        .ok(&["--on", "local,d7l", "watch", "--after", "0", "--count", "2"])
        .await;
    let mut seen: Vec<(String, String)> = replayed
        .lines()
        .map(|line| {
            let event: Value = serde_json::from_str(line).unwrap();
            (
                event["machine"].as_str().unwrap().to_string(),
                event["message"]["title"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("d7l".into(), "There".into()),
            ("local".into(), "Here".into())
        ]
    );

    std::fs::remove_file(machines.dir.path().join("calls")).unwrap();
    let mut child = machines
        .command(&["--on", "d7l", "watch", "--count", "1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let line = tokio::task::spawn_blocking(move || {
        BufReader::new(stdout).lines().next().unwrap().unwrap()
    });
    // The watch reads the last sequence number before it polls; wait for that read.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !machines.calls().contains("api events") {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{}",
            machines.calls()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    there.publish(&request("Later")).await.unwrap();
    let line = timeout(Duration::from_secs(10), line)
        .await
        .expect("the poll returns the new event")
        .unwrap();
    let event: Event = serde_json::from_str(&line).unwrap();
    assert_eq!(event.message.title, "Later");
    assert!(child.wait().unwrap().success());
}
