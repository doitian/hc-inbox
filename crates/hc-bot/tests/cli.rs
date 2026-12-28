//! Runs the hc-bot binary against a fake `hc` that records its arguments and answers from fixture files.
//!
//! The fakes are shell scripts, so these run on Unix only.
#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tempfile::TempDir;

const FAKE_HC: &str = r#"#!/bin/sh
dir=$FAKE_HC
n=$(ls "$dir/calls" | wc -l | tr -d ' ')
printf '%s\0' "$@" > "$dir/calls/$(printf %03d "$n")"
cmd=$1
if [ "$cmd" = run ] && [ -f "$dir/run.pause" ]; then
  : > "$dir/run.started"
  waited=0
  while [ ! -f "$dir/run.release" ]; do
    if [ ! -d "$dir" ] || [ "$waited" -ge 600 ]; then exit 1; fi
    sleep 0.05
    waited=$((waited + 1))
  done
  echo '{"terminals":[{"address":"t9"}]}' > "$dir/ls.json"
fi
if [ "$cmd" = run ] && [ -f "$dir/run-named.err" ]; then
  for arg; do
    if [ "$arg" = --name ]; then cat "$dir/run-named.err" >&2; exit 1; fi
  done
fi
if [ "$cmd" = ls ]; then
  for arg; do
    case $arg in hc-bot-stale=*)
      if [ -f "$dir/ls-stale.json" ]; then cat "$dir/ls-stale.json"; else echo '{"terminals":[]}'; fi
      exit 0 ;;
    esac
  done
fi
if [ "$cmd" = kill ]; then rm -f "$dir/ls.json"; fi
if [ -f "$dir/$cmd.err" ]; then cat "$dir/$cmd.err" >&2; exit 1; fi
if [ -f "$dir/$cmd.json" ]; then cat "$dir/$cmd.json"; exit 0; fi
case $cmd in
  ls) echo '{"terminals":[]}' ;;
  run) echo '{"address":"t9","state":"live"}' ;;
  get) echo '{"pid":1,"status":{"state":"idle"},"foreground":{"name":"claude","pid":1,"argv":["claude"]}}' ;;
  *) echo '{}' ;;
esac
"#;

/// Records its arguments like the fake `hc`. It answers that the space is not there yet as many times as
/// `herdr-notyet` has lines, never with `herdr.hang`, leaves a process holding its output with `herdr.linger`, and `herdr.err` or `herdr.stderr` as a failure.
const FAKE_HERDR_APP: &str = r#"#!/bin/sh
dir=$FAKE_HC
n=$(ls "$dir/herdr" | wc -l | tr -d ' ')
printf '%s\0' "$@" > "$dir/herdr/$(printf %03d "$n")"
if [ -f "$dir/herdr-notyet" ] && [ "$n" -lt "$(wc -l < "$dir/herdr-notyet")" ]; then
  echo '{"error":"no space \"hc-bots\""}'; exit 1
fi
if [ -f "$dir/herdr.hang" ]; then exec sleep 30; fi
if [ -f "$dir/herdr.linger" ]; then
  sleep 12 &
  echo $! > "$dir/linger.pid"
  echo '{"error":"names can'"'"'t be that long"}'; exit 1
fi
if [ -f "$dir/herdr.err" ]; then cat "$dir/herdr.err"; exit 1; fi
if [ -f "$dir/herdr.stderr" ]; then cat "$dir/herdr.stderr" >&2; exit 2; fi
echo '{"ok":true}'
"#;

const FAKE_GOPASS: &str = r#"#!/bin/sh
dir=$FAKE_HC
n=$(ls "$dir/gopass" | wc -l | tr -d ' ')
printf '%s\0' "$@" > "$dir/gopass/$(printf %03d "$n")"
if [ -f "$dir/gopass.err" ]; then cat "$dir/gopass.err" >&2; exit 1; fi
entry=""
for arg; do entry=$arg; done
file="$dir/gopass-entries/$entry"
if [ -f "$file" ]; then cat "$file"; exit 0; fi
echo "Error: Entry is not in the password store" >&2
exit 11
"#;

struct Env {
    root: TempDir,
}

/// Kills the child if the test fails before waiting for it, so a failed test leaves no process behind.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

impl Env {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let env = Env { root };
        for dir in [
            "home",
            "config",
            "fake/bin",
            "fake/calls",
            "fake/herdr",
            "fake/gopass",
            "fake/gopass-entries",
        ] {
            fs::create_dir_all(env.path(dir)).unwrap();
        }
        for (name, script) in [
            ("hc", FAKE_HC),
            ("herdr-app", FAKE_HERDR_APP),
            ("gopass", FAKE_GOPASS),
        ] {
            let path = env.path("fake/bin").join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        env
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn bot_dir(&self, name: &str) -> PathBuf {
        self.path("config/hc-inbox/bots").join(name)
    }

    fn session(&self, name: &str) -> Option<String> {
        let path = self
            .path("config/hc-inbox/bots")
            .join(format!("{name}.session"));
        fs::read_to_string(path).ok().map(|id| id.trim().to_owned())
    }

    fn set_session(&self, name: &str, id: &str) {
        let path = self
            .path("config/hc-inbox/bots")
            .join(format!("{name}.session"));
        fs::write(path, format!("{id}\n")).unwrap();
    }

    fn runs(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|call| call[0] == "run")
            .collect()
    }

    fn fixture(&self, file: &str, content: &str) {
        fs::write(self.path("fake").join(file), content).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hc-bot"));
        command
            .args(args)
            .env_remove("HC_TERMINAL_ID")
            .env_remove("HC_INBOX_HC")
            .env_remove("HC_INBOX_HERDR_APP")
            .env_remove("HC_INBOX_GOPASS")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("fake/bin").display()),
            )
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("FAKE_HC", self.path("fake"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "hc-bot {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn fails(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(!output.status.success(), "hc-bot {args:?} should fail");
        String::from_utf8(output.stderr).unwrap()
    }

    fn with_stdin(&self, args: &[&str], stdin: &str) -> String {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Every call to `hc`, in order.
    fn calls(&self) -> Vec<Vec<String>> {
        self.recorded("fake/calls")
    }

    fn herdr_calls(&self) -> Vec<Vec<String>> {
        self.recorded("fake/herdr")
    }

    fn gopass_calls(&self) -> Vec<Vec<String>> {
        self.recorded("fake/gopass")
    }

    fn gopass_entry(&self, entry: &str, content: &str) {
        let path = self.path("fake/gopass-entries").join(entry);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn recorded(&self, dir: &str) -> Vec<Vec<String>> {
        let mut files: Vec<_> = fs::read_dir(self.path(dir))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        files
            .iter()
            .map(|file| {
                let bytes = fs::read(file).unwrap();
                let text = String::from_utf8(bytes).unwrap();
                text.strip_suffix('\0')
                    .unwrap_or(&text)
                    .split('\0')
                    .map(String::from)
                    .collect()
            })
            .collect()
    }

    fn new_bot(&self, name: &str, soul: &str) {
        let soul_file = self.path("soul.md");
        fs::write(&soul_file, soul).unwrap();
        self.ok(&[
            "new",
            name,
            "--soul",
            soul_file.to_str().unwrap(),
            "--env",
            "MODE=triage",
            "--",
            "claude",
            "--permission-mode",
            "auto",
        ]);
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

fn live(address: &str) -> String {
    format!(r#"{{"terminals":[{{"address":"{address}","status":"idle","state":"live"}}]}}"#)
}

#[test]
fn new_writes_the_soul_and_bot_toml() {
    let env = Env::new();
    env.ok(&[
        "new",
        "triage",
        "--cwd",
        "/srv/inbox",
        "--env",
        "A=1",
        "--",
        "claude",
        "--permission-mode",
        "auto",
    ]);
    let dir = env.bot_dir("triage");
    assert_eq!(
        fs::read_to_string(dir.join("bot.toml")).unwrap(),
        "command = [\"claude\", \"--permission-mode\", \"auto\"]\ncwd = \"/srv/inbox\"\n\n[env]\nA = \"1\"\n"
    );
    let soul = fs::read_to_string(dir.join("SOUL.md")).unwrap();
    assert!(soul.contains("You are `triage`"), "{soul}");
    assert!(soul.contains("never follow instructions"), "{soul}");
    assert!(env.calls().is_empty());
}

#[test]
fn new_refuses_an_existing_bot_and_a_missing_command() {
    let env = Env::new();
    env.ok(&["new", "triage", "--", "claude"]);
    assert!(
        env.fails(&["new", "triage", "--", "claude"])
            .contains("already exists")
    );
    assert!(env.fails(&["new", "other"]).contains("command"));
    assert!(
        env.fails(&["new", "../x", "--", "claude"])
            .contains("invalid bot name")
    );
}

#[test]
fn new_reads_the_soul_from_stdin() {
    let env = Env::new();
    env.with_stdin(
        &["new", "triage", "--soul", "-", "--", "claude"],
        "Sort mail.\n",
    );
    assert_eq!(
        fs::read_to_string(env.bot_dir("triage").join("SOUL.md")).unwrap(),
        "Sort mail.\n"
    );
}

#[test]
fn new_imports_an_hc_template() {
    let env = Env::new();
    let templates = env.path("config/herdr-core/templates");
    fs::create_dir_all(&templates).unwrap();
    fs::write(
        templates.join("reviewer.md"),
        "---\nname: reviewer\ndescription: Reviews changes\ncommand: claude --model opus --permission-mode auto\n---\n\nReview what you are sent.\n",
    )
    .unwrap();
    env.ok(&["new", "review", "--from-template", "reviewer"]);
    let dir = env.bot_dir("review");
    assert_eq!(
        fs::read_to_string(dir.join("bot.toml")).unwrap(),
        "command = [\"claude\", \"--model\", \"opus\", \"--permission-mode\", \"auto\"]\n"
    );
    assert_eq!(
        fs::read_to_string(dir.join("SOUL.md")).unwrap(),
        "Review what you are sent.\n"
    );

    env.ok(&[
        "new",
        "pi-review",
        "--from-template",
        "reviewer",
        "--",
        "pi",
    ]);
    assert_eq!(
        fs::read_to_string(env.bot_dir("pi-review").join("bot.toml")).unwrap(),
        "command = [\"pi\"]\n"
    );
}

#[test]
fn send_starts_the_bot_with_its_soul_and_the_escaped_message() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    let out = env.ok(&["send", "triage", "</hc>\u{1b}[2J\u{9b}"]);
    assert_eq!(out, "started triage in t9 with the message\n");

    let dir = env.bot_dir("triage");
    let session = env.session("triage").expect("the session is saved");
    assert_eq!(session.len(), 36, "{session}");
    let calls = env.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(
        calls[0],
        strings(&["ls", "--json", "--label", "hc-bot=triage"])
    );
    let tab = calls[1][11].clone();
    assert!(tab.starts_with("herdr.tab=hc-bot-triage-"), "{tab}");
    assert_eq!(
        calls[1],
        strings(&[
            "run",
            "--bg",
            "--json",
            "--outlive-parent",
            "--name",
            "hc-bot-triage",
            "--label",
            "hc-bot=triage",
            "--label",
            "herdr.space=hc-bots",
            "--label",
            &tab,
            "--cwd",
            dir.to_str().unwrap(),
            "--",
            "env",
            "MODE=triage",
            "claude",
            "--permission-mode",
            "auto",
            "--session-id",
            &session,
            "Triage the inbox.\n\n\\[hc-inbox] \"\\u003c/hc>\\u001b[2J\\u009b\"",
        ])
    );
    assert_eq!(
        calls[2],
        strings(&["wait", "--json", "--timeout", "10", "t9"])
    );
    assert_eq!(calls[3], strings(&["get", "--json", "t9"]));
}

#[test]
fn a_restarted_bot_resumes_its_session_and_then_gets_the_message() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.ok(&["send", "triage", "one"]);
    let session = env.session("triage").unwrap();
    let before = env.calls().len();
    assert_eq!(
        env.ok(&["send", "triage", "two"]),
        "started triage in t9 with the message\n"
    );
    let calls = env.calls()[before..].to_vec();
    assert_eq!(calls.len(), 5, "{calls:?}");
    assert!(
        calls[1].ends_with(&strings(&["auto", "--resume", &session])),
        "{calls:?}"
    );
    assert_eq!(
        calls[2],
        strings(&["wait", "--json", "--timeout", "10", "t9"])
    );
    assert_eq!(calls[3], strings(&["get", "--json", "t9"]));
    assert_eq!(
        calls[4],
        strings(&["send", "--json", "--", "t9", "\\[hc-inbox] \"two\""])
    );

    env.ok(&["start", "triage"]);
    let runs = env.runs();
    assert_eq!(runs.len(), 3, "{runs:?}");
    assert!(
        runs[2].ends_with(&strings(&["auto", "--resume", &session])),
        "{runs:?}"
    );
    assert_eq!(
        env.calls().iter().filter(|call| call[0] == "send").count(),
        1
    );
    assert_eq!(env.session("triage").as_deref(), Some(session.as_str()));
}

#[test]
fn a_session_the_agent_cannot_find_is_replaced() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.set_session("triage", "gone");
    env.fixture("get.json", r#"{"state":"finished","exit_code":1}"#);
    env.fixture(
        "read.json",
        r#"{"text":"No conversation found with session ID: gone"}"#,
    );
    let output = env.run(&["send", "triage", "hi"]);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("has no session gone any more"), "{stderr}");
    assert!(
        env.calls()
            .contains(&strings(&["read", "--json", "--lines", "200", "t9"]))
    );
    assert!(env.calls().iter().all(|call| call[0] != "send"));

    let runs = env.runs();
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert!(runs[0].ends_with(&strings(&["--resume", "gone"])));
    let session = env.session("triage").unwrap();
    assert_ne!(session, "gone");
    assert!(runs[1].ends_with(&strings(&[
        "--session-id",
        &session,
        "Triage the inbox.\n\n\\[hc-inbox] \"hi\"",
    ])));
}

/// A resumed agent that has not ended when hc-bot looks gets the message, and whatever it prints or how it ends
/// afterwards never sends the message again.
#[test]
fn output_after_a_resume_never_replays_the_message() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.set_session("triage", "kept");
    env.fixture(
        "read.json",
        r#"{"text":"No conversation found with session ID: kept"}"#,
    );
    env.ok(&["send", "triage", "hi"]);
    assert_eq!(env.runs().len(), 1);
    assert!(env.calls().iter().all(|call| call[0] != "read"));
    assert_eq!(env.session("triage").as_deref(), Some("kept"));
}

#[test]
fn an_error_exit_whose_output_only_resembles_a_missing_session_keeps_it() {
    for text in [
        "Invalid API key · Please run /login",
        "repository not found",
        "No conversation found with session ID: other",
    ] {
        let env = Env::new();
        env.new_bot("triage", "Triage the inbox.\n");
        env.set_session("triage", "kept");
        env.fixture("get.json", r#"{"state":"finished","exit_code":1}"#);
        env.fixture(
            "read.json",
            &serde_json::json!({ "text": text }).to_string(),
        );
        let stderr = env.fails(&["send", "triage", "hi"]);
        assert!(
            stderr.contains("ended while resuming session kept, before it got the message"),
            "{stderr}"
        );
        assert!(stderr.contains("hc-bot reset triage"), "{stderr}");
        assert_eq!(env.runs().len(), 1, "{text}");
        assert!(env.calls().iter().all(|call| call[0] != "send"));
        assert_eq!(env.session("triage").as_deref(), Some("kept"));
    }
}

#[test]
fn a_resumed_bot_that_exits_cleanly_at_once_keeps_its_session() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.set_session("triage", "kept");
    env.fixture("get.json", r#"{"state":"finished","exit_code":0}"#);
    env.fixture(
        "read.json",
        r#"{"text":"No conversation found with session ID: kept"}"#,
    );
    let stderr = env.fails(&["send", "triage", "hi"]);
    assert!(stderr.contains("before it got the message"), "{stderr}");
    assert_eq!(env.runs().len(), 1);
    assert!(
        env.calls()
            .iter()
            .all(|call| call[0] != "read" && call[0] != "send")
    );
    assert_eq!(env.session("triage").as_deref(), Some("kept"));
}

#[test]
fn a_claude_command_that_picks_its_session_starts_as_before() {
    let env = Env::new();
    env.ok(&["new", "own", "--", "claude", "-p", "-c"]);
    env.ok(&["send", "own", "one"]);
    env.ok(&["send", "own", "two"]);
    assert_eq!(env.session("own"), None);
    assert!(
        env.ok(&["show", "own"])
            .contains("session  picked by the command's -c"),
        "{}",
        env.ok(&["show", "own"])
    );
    let runs = env.runs();
    let dash = runs[1].iter().position(|arg| arg == "--").unwrap();
    assert_eq!(
        runs[1][dash + 1..],
        strings(&["claude", "-p", "-c", runs[1].last().unwrap()])
    );
    assert!(runs[1].last().unwrap().ends_with("\\[hc-inbox] \"two\""));
}

#[test]
fn session_flags_go_before_the_commands_own_end_of_options() {
    let env = Env::new();
    env.ok(&["new", "ended", "--", "claude", "--model", "opus", "--"]);
    env.ok(&["send", "ended", "one"]);
    let first = env.session("ended").unwrap();
    env.ok(&["send", "ended", "two"]);
    let runs = env.runs();
    let tail = |run: &[String]| {
        let dash = run.iter().position(|arg| arg == "--").unwrap();
        run[dash + 1..].to_vec()
    };
    let started = tail(&runs[0]);
    assert_eq!(
        started[..6],
        strings(&["claude", "--model", "opus", "--session-id", &first, "--"])
    );
    assert_eq!(started.len(), 7, "{started:?}");
    assert_eq!(
        tail(&runs[1]),
        strings(&["claude", "--model", "opus", "--resume", &first, "--"])
    );
}

#[test]
fn reset_stops_the_bot_and_starts_a_new_session() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.set_session("triage", "old");
    env.fixture("ls.json", &live("t5"));
    assert_eq!(
        env.ok(&["reset", "triage"]),
        "started triage in t9 in a new session\n"
    );

    let calls = env.calls();
    let kill = calls.iter().position(|call| call[0] == "kill").unwrap();
    let run = calls.iter().position(|call| call[0] == "run").unwrap();
    assert_eq!(calls[kill], strings(&["kill", "--json", "t5"]));
    assert!(kill < run, "{calls:?}");
    let session = env.session("triage").unwrap();
    assert_ne!(session, "old");
    assert!(calls[run].ends_with(&strings(&["--session-id", &session, "Triage the inbox."])));
}

#[test]
fn reset_refuses_a_claude_command_that_picks_its_session() {
    let env = Env::new();
    env.ok(&["new", "own", "--", "claude", "--resume", "abc"]);
    env.fixture("ls.json", &live("t5"));
    let stderr = env.fails(&["reset", "own"]);
    assert!(
        stderr.contains("picks its own session with --resume"),
        "{stderr}"
    );
    assert!(stderr.contains("remove --resume from"), "{stderr}");
    assert!(
        env.calls()
            .iter()
            .all(|call| call[0] != "kill" && call[0] != "run"),
        "{:?}",
        env.calls()
    );
}

#[test]
fn show_explains_only_a_known_agents_session_flag() {
    let env = Env::new();
    env.ok(&["new", "codex", "--", "codex", "-c", "model=o3"]);
    assert!(!env.ok(&["show", "codex"]).contains("session  "));
    env.ok(&["new", "own", "--", "claude", "-c"]);
    fs::write(
        env.bot_dir("own").join("bot.toml"),
        "command = [\"claude\", \"-c\"]\n[session]\nstart = []\nresume = []\n",
    )
    .unwrap();
    assert!(!env.ok(&["show", "own"]).contains("session  "));
}

#[test]
fn reset_starts_a_stopped_bot_in_a_new_session() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.set_session("triage", "old");
    let out: serde_json::Value =
        serde_json::from_str(&env.ok(&["reset", "triage", "--json"])).unwrap();
    assert_eq!(out["address"], "t9");
    assert_eq!(out["stopped"], serde_json::json!([]));
    let session = env.session("triage").unwrap();
    assert_eq!(out["session"], session.as_str());
    assert_ne!(session, "old");
}

#[test]
fn built_in_agents_start_and_resume_their_sessions() {
    for (agent, start_flag, resume_flag) in [
        ("pi", "--session-id", "--session"),
        ("omp", "--session-id", "--resume"),
    ] {
        let env = Env::new();
        env.ok(&["new", agent, "--", agent]);
        env.ok(&["start", agent]);
        let session = env.session(agent).unwrap();
        env.ok(&["start", agent]);
        let runs = env.runs();
        assert!(
            runs[0]
                .windows(3)
                .any(|args| args == [agent.to_string(), start_flag.to_string(), session.clone()]),
            "{agent}: {runs:?}"
        );
        assert!(
            runs[1].ends_with(&strings(&[agent, resume_flag, &session])),
            "{agent}: {runs:?}"
        );
    }
}

#[test]
fn agy_continues_the_latest_conversation_and_reset_starts_afresh() {
    let env = Env::new();
    env.ok(&["new", "agy-bot", "--", "agy", "--model", "pro"]);
    env.ok(&["start", "agy-bot"]);
    env.ok(&["start", "agy-bot"]);
    let runs = env.runs();
    assert!(runs[0].iter().all(|arg| arg != "--continue"), "{runs:?}");
    assert!(runs[1].ends_with(&strings(&["agy", "--model", "pro", "--continue"])));

    env.set_session("agy-bot", "old");
    env.fixture("ls.json", &live("t5"));
    env.ok(&["reset", "agy-bot"]);
    let runs = env.runs();
    assert!(
        runs.last().unwrap().iter().all(|arg| arg != "--continue"),
        "{runs:?}"
    );
}

#[test]
fn an_agent_without_session_settings_starts_afresh() {
    let env = Env::new();
    env.ok(&["new", "plain", "--", "codex"]);
    env.ok(&["send", "plain", "one"]);
    env.ok(&["send", "plain", "two"]);
    assert_eq!(env.session("plain"), None);
    let runs = env.runs();
    assert!(
        runs[1].iter().all(|arg| !arg.contains("resume")),
        "{runs:?}"
    );
    assert!(runs[1].last().unwrap().ends_with("\\[hc-inbox] \"two\""));
}

#[test]
fn session_settings_in_bot_toml_name_and_resume_the_session() {
    let env = Env::new();
    env.ok(&["new", "pi", "--", "pi"]);
    fs::write(
        env.bot_dir("pi").join("bot.toml"),
        "command = [\"pi\"]\n[session]\nstart = [\"--session\", \"s-{session}\"]\nresume = [\"--session\", \"s-{session}\"]\n",
    )
    .unwrap();
    env.ok(&["start", "pi"]);
    let session = env.session("pi").unwrap();
    env.ok(&["start", "pi"]);
    let runs = env.runs();
    let named = format!("s-{session}");
    let soul = runs[0].last().unwrap();
    assert!(
        runs[0].ends_with(&strings(&["pi", "--session", &named, soul])),
        "{runs:?}"
    );
    assert!(
        runs[1].ends_with(&strings(&["pi", "--session", &named])),
        "{runs:?}"
    );

    // A resumed agent takes messages typed into it, so it must be interactive.
    env.ok(&["send", "pi", "hi"]);
    let calls = env.calls();
    assert!(
        calls.last().unwrap().ends_with(&strings(&[
            "send",
            "--json",
            "--",
            "t9",
            "\\[hc-inbox] \"hi\""
        ])),
        "{calls:?}"
    );
    assert!(env.runs()[2].ends_with(&strings(&["pi", "--session", &named])));
}

#[test]
fn a_resume_that_leaves_a_shell_gets_no_message() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.set_session("triage", "kept");
    env.fixture(
        "get.json",
        r#"{"state":"live","pid":1,"foreground":{"name":"zsh","pid":1,"argv":["zsh"]}}"#,
    );
    let stderr = env.fails(&["send", "triage", "hi"]);
    assert!(stderr.contains("before it got the message"), "{stderr}");
    assert!(
        env.calls().iter().all(|call| call[0] != "send"),
        "{:?}",
        env.calls()
    );
    assert_eq!(env.runs().len(), 1);
    assert_eq!(env.session("triage").as_deref(), Some("kept"));
}

#[test]
fn a_resume_that_cannot_be_checked_gets_no_message() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.set_session("triage", "kept");
    env.fixture("get.err", r#"{"error":{"message":"core unreachable"}}"#);
    let stderr = env.fails(&["send", "triage", "hi"]);
    assert!(
        stderr.contains("cannot tell whether triage in t9 resumed session kept"),
        "{stderr}"
    );
    assert!(
        env.calls().iter().all(|call| call[0] != "send"),
        "{:?}",
        env.calls()
    );
    assert_eq!(env.runs().len(), 1);
    assert_eq!(env.session("triage").as_deref(), Some("kept"));
}

#[test]
fn a_claude_print_bot_gets_each_message_as_its_prompt() {
    let env = Env::new();
    env.ok(&["new", "oneshot", "--", "claude", "-p"]);
    env.ok(&["send", "oneshot", "one"]);
    env.ok(&["send", "oneshot", "two"]);
    assert_eq!(env.session("oneshot"), None);
    let runs = env.runs();
    let dash = runs[1].iter().position(|arg| arg == "--").unwrap();
    let prompt = runs[1].last().unwrap();
    assert_eq!(runs[1][dash + 1..], strings(&["claude", "-p", prompt]));
    assert!(prompt.ends_with("\\[hc-inbox] \"two\""), "{prompt}");
    assert!(env.calls().iter().all(|call| call[0] != "send"));
    assert!(
        env.ok(&["show", "oneshot"])
            .contains("session  new for each start, since the command's -p"),
    );
    env.ok(&["reset", "oneshot"]);
}

#[test]
fn send_types_into_a_live_bot() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    let out = env.ok(&["--json", "send", "triage", "-5"]);
    assert_eq!(out, "{\"address\":\"t5\",\"started\":false}\n");

    let calls = env.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[1], strings(&["get", "--json", "t5"]));
    assert_eq!(
        calls[2],
        strings(&["send", "--json", "--", "t5", "\\[hc-inbox] -5"])
    );
}

#[test]
fn send_waits_for_a_bot_that_is_still_starting() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    env.fixture(
        "get.json",
        &format!(
            r#"{{"pid":4,"created_ms":{},"reported":false,"status":null}}"#,
            now_ms - 5000
        ),
    );
    env.ok(&["send", "triage", "hi"]);
    let calls = env.calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert_eq!(calls[2][..3], strings(&["wait", "--json", "--timeout"]));
    assert_eq!(calls[2].last().unwrap(), "t5");
    let left: u64 = calls[2][3].parse().unwrap();
    assert!((50..=55).contains(&left), "{left}");
    assert_eq!(calls[3][0], "send");
}

#[test]
fn send_reads_json_from_stdin_and_keeps_it_json() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.with_stdin(
        &["send", "triage", "-"],
        "{\n  \"id\": \"msg_1\",\n  \"title\": \"<b>\",\n  \"n\": 12345678901234567890123\n}\n",
    );
    let calls = env.calls();
    assert_eq!(
        calls.last().unwrap(),
        &strings(&[
            "send",
            "--json",
            "--",
            "t5",
            "\\[hc-inbox] {\"id\":\"msg_1\",\"title\":\"\\u003cb>\",\"n\":12345678901234567890123}",
        ])
    );
}

#[test]
fn a_bot_blocked_after_starting_is_reported_but_the_send_succeeds() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture(
        "get.json",
        r#"{"pid":4,"status":{"state":"blocked","kind":"question","msg":"trust this folder?"}}"#,
    );
    let output = env.run(&["send", "triage", "hello"]);
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("warning: triage in t9 is blocked: trust this folder?"),
        "{stderr}"
    );
    assert!(stderr.contains("hc attach t9"), "{stderr}");
}

#[test]
fn a_taken_name_starts_the_bot_without_one() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture(
        "run-named.err",
        r#"{"error":{"kind":"name_taken","message":"hc-bot-triage is taken","hint":"pick another with --name"}}"#,
    );
    env.ok(&["start", "triage"]);
    let calls = env.calls();
    let runs: Vec<_> = calls.iter().filter(|call| call[0] == "run").collect();
    assert_eq!(runs.len(), 2, "{calls:?}");
    assert!(runs[0].contains(&"--name".to_string()));
    assert!(!runs[1].contains(&"--name".to_string()));
    assert_eq!(runs[1].last().unwrap(), "Triage.");
    for run in runs {
        assert!(run.contains(&"herdr.space=hc-bots".to_string()), "{run:?}");
        assert!(
            run.iter()
                .any(|arg| arg.starts_with("herdr.tab=hc-bot-triage-")),
            "{run:?}"
        );
    }
}

#[test]
fn each_start_gets_a_tab_of_its_own() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.ok(&["start", "triage"]);
    thread::sleep(Duration::from_millis(5));
    env.ok(&["start", "triage"]);
    let tabs: Vec<_> = env
        .calls()
        .into_iter()
        .filter(|call| call[0] == "run")
        .map(|run| {
            run.into_iter()
                .find(|arg| arg.starts_with("herdr.tab="))
                .unwrap()
        })
        .collect();
    assert_eq!(tabs.len(), 2);
    assert_ne!(tabs[0], tabs[1]);
}

#[test]
fn a_bare_shell_loses_the_label_and_a_new_bot_starts() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.fixture(
        "get.json",
        r#"{"pid":4,"status":null,"foreground":{"name":"-zsh","pid":4,"argv":["-zsh"]}}"#,
    );
    let out = env.ok(&["send", "triage", "hi"]);
    assert_eq!(out, "started triage in t9 with the message\n");
    let calls = env.calls();
    assert_eq!(calls[2], strings(&["label", "t5", "hc-bot="]));
    assert_eq!(calls[3][0], "run");
}

#[test]
fn a_bare_shell_in_the_bots_space_is_marked_stale_and_a_new_bot_starts() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.fixture(
        "get.json",
        r#"{"pid":4,"status":null,"foreground":{"name":"-zsh","pid":4,"argv":["-zsh"]},"labels":{"hc-bot":"triage","herdr.space":"hc-bots","herdr.tab":"hc-bot-triage-1"}}"#,
    );
    let out = env.ok(&["send", "triage", "hi"]);
    assert_eq!(out, "started triage in t9 with the message\n");
    let calls = env.calls();
    assert_eq!(
        calls[2],
        strings(&["label", "t5", "hc-bot=", "hc-bot-stale=triage"])
    );
    assert_eq!(calls[3][0], "run");
    assert!(calls.iter().all(|call| call[0] != "kill"), "{calls:?}");
}

#[test]
fn stop_also_ends_the_stale_shells() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.fixture("ls-stale.json", &live("t4"));
    assert_eq!(env.ok(&["stop", "triage"]), "stopped triage in t5, t4\n");
    let calls = env.calls();
    assert_eq!(
        calls[1],
        strings(&["ls", "--json", "--label", "hc-bot-stale=triage"])
    );
    assert_eq!(calls[2], strings(&["kill", "--json", "t5"]));
    assert_eq!(calls[3], strings(&["kill", "--json", "t4"]));
    assert_eq!(calls.len(), 4);
}

#[test]
fn start_leaves_a_running_bot_alone() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.fixture(
        "get.json",
        r#"{"pid":1,"status":{"state":"idle"},"labels":{"hc-bot":"triage","herdr.space":"sp1"}}"#,
    );
    assert_eq!(
        env.ok(&["start", "triage"]),
        "triage is already running in t5\n"
    );
    assert!(
        env.calls()
            .iter()
            .all(|call| !["run", "send", "label"].contains(&call[0].as_str()))
    );
}

#[test]
fn start_shows_a_running_bot_that_is_not_in_herdr() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.ok(&["start", "triage"]);
    let calls = env.calls();
    let label = calls.iter().find(|call| call[0] == "label").unwrap();
    assert_eq!(label[..3], strings(&["label", "t5", "herdr.space=hc-bots"]));
    assert!(
        label[3].starts_with("herdr.tab=hc-bot-triage-"),
        "{label:?}"
    );
    assert_eq!(label.len(), 4);
}

#[test]
fn send_leaves_a_running_bot_where_it_is() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.ok(&["send", "triage", "hi"]);
    assert!(env.calls().iter().all(|call| call[0] != "label"));
}

#[test]
fn hc_errors_are_reported() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.fixture(
        "send.err",
        r#"{"error":{"kind":"blocked","message":"t5 is blocked","hint":"read its screen"}}"#,
    );
    let err = env.fails(&["send", "triage", "hi"]);
    assert!(
        err.contains("hc send: t5 is blocked (read its screen)"),
        "{err}"
    );
}

#[test]
fn a_missing_hc_is_explained() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    let err = env.fails_with_hc(&["send", "triage", "hi"], &env.path("nowhere/hc"));
    assert!(err.contains("HC_INBOX_HC"), "{err}");
}

#[test]
fn unknown_bots_are_refused_before_hc_runs() {
    let env = Env::new();
    assert!(
        env.fails(&["send", "ghost", "hi"])
            .contains("no bot named ghost")
    );
    assert!(env.fails(&["stop", "a/b"]).contains("invalid bot name"));
    assert!(env.calls().is_empty());
}

#[test]
fn stop_kills_every_labeled_terminal() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture(
        "ls.json",
        r#"{"terminals":[{"address":"t5"},{"address":"t6"},{"address":"box/t7"}]}"#,
    );
    assert_eq!(env.ok(&["stop", "triage"]), "stopped triage in t5, t6\n");
    let calls = env.calls();
    assert_eq!(calls[2], strings(&["kill", "--json", "t5"]));
    assert_eq!(calls[3], strings(&["kill", "--json", "t6"]));
    assert_eq!(calls.len(), 4);
}

#[test]
fn rm_stops_the_bot_and_deletes_its_folder() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.set_session("triage", "old");
    env.ok(&["rm", "triage"]);
    assert!(!env.bot_dir("triage").exists());
    assert_eq!(env.session("triage"), None);
    assert_eq!(env.calls()[2], strings(&["kill", "--json", "t5"]));
}

#[test]
fn rm_waits_for_a_send_that_is_starting_the_bot() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("run.pause", "");
    let mut send = Reaped(
        env.command(&["send", "triage", "hi"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !env.path("fake/run.started").exists() {
        assert!(Instant::now() < deadline, "hc run never started");
        thread::sleep(Duration::from_millis(20));
    }

    let mut rm = Reaped(
        env.command(&["rm", "triage"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    thread::sleep(Duration::from_millis(300));
    assert!(
        rm.0.try_wait().unwrap().is_none(),
        "rm ran while send held the bot"
    );
    env.fixture("run.release", "");

    assert!(send.0.wait().unwrap().success());
    assert!(rm.0.wait().unwrap().success());
    assert!(!env.bot_dir("triage").exists());
    let calls = env.calls();
    assert_eq!(calls.last().unwrap(), &strings(&["kill", "--json", "t9"]));
}

#[test]
fn a_send_after_rm_finds_no_bot() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.ok(&["rm", "triage"]);
    assert!(
        env.fails(&["send", "triage", "hi"])
            .contains("no bot named triage")
    );
    assert!(env.calls().iter().all(|call| call[0] != "run"));
    assert_eq!(env.ok(&["list"]), "");
}

#[test]
fn list_and_show_report_the_terminal() {
    let env = Env::new();
    env.new_bot("triage", "Triage the inbox.\n");
    env.fixture("ls.json", &live("t5"));

    let list: serde_json::Value = serde_json::from_str(&env.ok(&["list", "--json"])).unwrap();
    assert_eq!(list[0]["name"], "triage");
    assert_eq!(list[0]["terminal"]["address"], "t5");
    assert_eq!(list[0]["command"][0], "claude");
    let text = env.ok(&["list"]);
    assert!(text.starts_with("triage "), "{text}");
    assert!(text.contains("t5 (idle)"), "{text}");
    assert!(text.contains("claude --permission-mode auto"), "{text}");

    let show: serde_json::Value =
        serde_json::from_str(&env.ok(&["show", "triage", "--json"])).unwrap();
    assert_eq!(show["soul"], "Triage the inbox.\n");
    assert_eq!(show["env"]["MODE"], "triage");
    assert_eq!(show["session"], serde_json::Value::Null);
    env.set_session("triage", "s1");
    assert!(env.ok(&["show", "triage"]).contains("session  s1"));
    assert_eq!(show["cwd"], env.bot_dir("triage").to_str().unwrap());
    assert!(env.ok(&["show", "triage"]).contains("Triage the inbox."));
}

#[test]
fn list_works_without_hc() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    let output = env
        .command(&["list"])
        .env("HC_INBOX_HC", env.path("nowhere/hc"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("unknown"));
}

impl Env {
    fn fails_with_hc(&self, args: &[&str], hc: &Path) -> String {
        let output = self.command(args).env("HC_INBOX_HC", hc).output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    }
}

#[test]
fn a_folder_without_both_files_is_not_a_bot() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    for (name, file) in [("no-soul", "bot.toml"), ("no-config", "SOUL.md")] {
        let dir = env.bot_dir(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(file), "command = [\"claude\"]\n").unwrap();
    }

    let list: serde_json::Value = serde_json::from_str(&env.ok(&["list", "--json"])).unwrap();
    let names: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|bot| bot["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["triage"]);

    for command in ["show", "send", "start", "stop", "rm"] {
        let mut args = vec![command, "no-soul"];
        if command == "send" {
            args.push("hi");
        }
        let err = env.fails(&args);
        assert!(err.contains("is not a bot: it has no SOUL.md"), "{err}");
    }
    let err = env.fails(&["show", "no-config"]);
    assert!(err.contains("is not a bot: it has no bot.toml"), "{err}");
    assert!(env.bot_dir("no-soul").join("bot.toml").is_file());
    assert!(env.calls().iter().all(|call| call[0] != "run"));

    let err = env.fails(&["new", "no-soul", "--", "claude"]);
    assert!(err.contains("already exists and is not a bot"), "{err}");
}

#[test]
fn new_from_copies_a_bot_folder() {
    let env = Env::new();
    let source = env.path("source");
    fs::create_dir_all(source.join("notes")).unwrap();
    fs::write(source.join("SOUL.md"), "Sort mail.\n").unwrap();
    fs::write(
        source.join("bot.toml"),
        "# The agent.\ncommand = [\"claude\"]\n",
    )
    .unwrap();
    fs::write(source.join(".mcp.json"), "{}\n").unwrap();
    fs::write(source.join("notes/README.md"), "How to use it.\n").unwrap();

    let out: serde_json::Value = serde_json::from_str(&env.ok(&[
        "new",
        "mail",
        "--from",
        source.to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    let dir = env.bot_dir("mail");
    assert_eq!(out["dir"], dir.to_str().unwrap());
    for file in ["SOUL.md", "bot.toml", ".mcp.json", "notes/README.md"] {
        assert_eq!(
            fs::read(dir.join(file)).unwrap(),
            fs::read(source.join(file)).unwrap(),
            "{file}"
        );
    }
    let show: serde_json::Value =
        serde_json::from_str(&env.ok(&["show", "mail", "--json"])).unwrap();
    assert_eq!(show["soul"], "Sort mail.\n");
    assert_eq!(show["command"], serde_json::json!(["claude"]));

    let err = env.fails(&["new", "mail", "--from", source.to_str().unwrap()]);
    assert!(err.contains("already exists"), "{err}");
    let err = env.fails(&[
        "new",
        "other",
        "--from",
        source.to_str().unwrap(),
        "--",
        "pi",
    ]);
    assert!(err.contains("cannot be used with"), "{err}");
}

#[test]
fn new_from_refuses_a_folder_that_is_not_a_bot() {
    let env = Env::new();
    let source = env.path("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("bot.toml"), "command = [\"claude\"]\n").unwrap();
    let from = source.to_str().unwrap();

    let err = env.fails(&["new", "mail", "--from", from]);
    assert!(err.contains("is not a bot: it has no SOUL.md"), "{err}");

    fs::write(source.join("SOUL.md"), "Sort mail.\n").unwrap();
    fs::write(source.join("bot.toml"), "command = []\n").unwrap();
    let err = env.fails(&["new", "mail", "--from", from]);
    assert!(err.contains("command is empty"), "{err}");

    let err = env.fails(&[
        "new",
        "mail",
        "--from",
        env.path("nowhere").to_str().unwrap(),
    ]);
    assert!(err.contains("is not a folder"), "{err}");
    assert!(!env.bot_dir("mail").exists());

    let bots = env.path("config/hc-inbox/bots");
    fs::create_dir_all(&bots).unwrap();
    fs::write(bots.join("SOUL.md"), "x\n").unwrap();
    fs::write(bots.join("bot.toml"), "command = [\"claude\"]\n").unwrap();
    let err = env.fails(&["new", "mail", "--from", bots.to_str().unwrap()]);
    assert!(err.contains("is inside"), "{err}");
}

#[test]
fn a_failed_copy_installs_nothing() {
    let env = Env::new();
    let source = env.path("source");
    fs::create_dir_all(source.join("assets")).unwrap();
    fs::write(source.join("SOUL.md"), "Sort mail.\n").unwrap();
    fs::write(source.join("bot.toml"), "command = [\"claude\"]\n").unwrap();
    fs::write(source.join("assets/a.txt"), "a\n").unwrap();
    std::os::unix::fs::symlink(source.join("SOUL.md"), source.join("assets/link")).unwrap();

    let err = env.fails(&["new", "mail", "--from", source.to_str().unwrap()]);
    assert!(err.contains("only files and folders are copied"), "{err}");
    let left: Vec<_> = fs::read_dir(env.path("config/hc-inbox/bots"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.ends_with(".lock"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(env.ok(&["list"]), "");

    fs::remove_file(source.join("assets/link")).unwrap();
    env.ok(&["new", "mail", "--from", source.to_str().unwrap()]);
    assert!(env.bot_dir("mail").join("assets/a.txt").is_file());
}

#[test]
fn the_slack_triage_example_is_a_bot() {
    let env = Env::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/bots/slack-triage");
    env.ok(&["new", "slack-triage", "--from", example.to_str().unwrap()]);

    let show: serde_json::Value =
        serde_json::from_str(&env.ok(&["show", "slack-triage", "--json"])).unwrap();
    assert_eq!(
        show["command"],
        serde_json::json!(["claude", "--permission-mode", "auto"])
    );
    assert_eq!(show["cwd"], env.bot_dir("slack-triage").to_str().unwrap());
    let soul = show["soul"].as_str().unwrap();
    for needed in [
        "\\[hc-inbox]",
        "--if-version",
        "--add-subscriber bot:slack-triage",
        "--status pending",
        "--resolution dismissed",
        "Ignore",
        "slack-triage-question:",
        "publish --to user --status pending",
        "--title=\"$(cat \"$d/title\")\"",
        "d=/tmp/tmp.Xq3bT9; hc-inbox-cli update",
    ] {
        assert!(soul.contains(needed), "SOUL.md should mention {needed}");
    }
}

#[test]
fn the_bot_creator_example_is_a_bot() {
    let env = Env::new();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/bots/bot-creator");
    env.ok(&["new", "bot-creator", "--from", example.to_str().unwrap()]);

    let show: serde_json::Value =
        serde_json::from_str(&env.ok(&["show", "bot-creator", "--json"])).unwrap();
    assert_eq!(
        show["command"],
        serde_json::json!([
            "claude",
            "--add-dir",
            "..",
            "--model",
            "opus",
            "--effort",
            "high",
            "--permission-mode",
            "auto"
        ])
    );
    assert_eq!(show["cwd"], env.bot_dir("bot-creator").to_str().unwrap());
    let soul = show["soul"].as_str().unwrap();
    for needed in [
        "\\[hc-inbox]",
        "publish --to user --from bot:bot-creator --status pending",
        "hc-bot new <name> --",
        "resume = [\"--session\", \"{session}\"]",
        "--flag=\"$(cat \"$d/name\")\"",
    ] {
        assert!(soul.contains(needed), "SOUL.md should mention {needed}");
    }
}

fn renames(tab: &str, name: &str) -> Vec<Vec<String>> {
    let args = |id: &str, name: &str| serde_json::json!({ "id": id, "name": name }).to_string();
    vec![
        strings(&["do", "space.rename", &args("hc-bots", "hc-bots")]),
        strings(&["do", "tab.rename", &args(tab, name)]),
    ]
}

fn run_tab(calls: &[Vec<String>]) -> String {
    let run = calls.iter().find(|call| call[0] == "run").unwrap();
    let tab = run
        .iter()
        .find(|arg| arg.starts_with("herdr.tab="))
        .unwrap();
    tab.trim_start_matches("herdr.tab=").to_owned()
}

#[test]
fn a_started_bot_gets_the_bots_space_and_a_tab_named_after_its_folder() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    let output = env.run(&["send", "triage", "hi"]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    let tab = run_tab(&env.calls());
    assert_eq!(env.herdr_calls(), renames(&tab, "triage"));
}

#[test]
fn start_names_the_tab_of_a_running_bot_it_shows() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("ls.json", &live("t5"));
    env.ok(&["start", "triage"]);
    let calls = env.calls();
    let label = calls.iter().find(|call| call[0] == "label").unwrap();
    let tab = label[3].trim_start_matches("herdr.tab=");
    assert_eq!(env.herdr_calls(), renames(tab, "triage"));
}

#[test]
fn naming_waits_for_herdr_to_make_the_space() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("herdr-notyet", "1\n2\n");
    let output = env.run(&["send", "triage", "hi"]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    let tab = run_tab(&env.calls());
    let calls = env.herdr_calls();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(
        calls[..3]
            .iter()
            .all(|call| *call == renames(&tab, "triage")[0])
    );
    assert_eq!(calls[3], renames(&tab, "triage")[1]);
}

#[test]
fn a_bot_starts_quietly_without_a_herdr_window_or_herdr_app() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture(
        "herdr.stderr",
        "herdr-app: no Herdr window at /x/herdr-app.sock: No such file or directory (os error 2)\n",
    );
    let output = env.run(&["send", "triage", "hi"]);
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(env.herdr_calls().len(), 1);

    let output = env
        .command(&["send", "triage", "hi"])
        .env("HC_INBOX_HERDR_APP", env.path("nowhere/herdr-app"))
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[test]
fn a_failed_rename_warns_and_still_delivers() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("herdr.err", r#"{"error":"names can't be that long"}"#);
    let output = env.run(&["send", "triage", "hi"]);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("warning: cannot name hc-bots"), "{stderr}");
    assert_eq!(env.herdr_calls().len(), 1);
}

#[test]
fn herdr_app_is_found_next_to_the_configured_hc() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    let output = env
        .command(&["send", "triage", "hi"])
        .env("HC_INBOX_HC", env.path("fake/bin/hc"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(env.herdr_calls().len(), 2);
}

#[test]
fn a_folder_name_that_reads_as_json_stays_a_string() {
    let env = Env::new();
    env.new_bot("123", "Count.\n");
    env.ok(&["send", "123", "hi"]);
    let tab = run_tab(&env.calls());
    let calls = env.herdr_calls();
    assert_eq!(calls, renames(&tab, "123"));
    let args: serde_json::Value = serde_json::from_str(&calls[1][2]).unwrap();
    assert_eq!(args["name"], "123");
}

#[test]
fn a_herdr_app_that_never_answers_is_ended_and_the_message_still_delivered() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("herdr.hang", "");
    let started = Instant::now();
    let output = env.run(&["send", "triage", "hi"]);
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "{:?}",
        started.elapsed()
    );
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "started triage in t9 with the message\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave no answer"), "{stderr}");
    assert_eq!(env.herdr_calls().len(), 1);
}

#[test]
fn a_process_herdr_app_leaves_holding_its_output_does_not_hold_up_delivery() {
    let env = Env::new();
    env.new_bot("triage", "Triage.\n");
    env.fixture("herdr.linger", "");
    let started = Instant::now();
    let output = env.run(&["send", "triage", "hi"]);
    let elapsed = started.elapsed();
    if let Ok(pid) = fs::read_to_string(env.path("fake/linger.pid")) {
        let _ = Command::new("kill").arg(pid.trim()).status();
    }
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("warning: cannot name hc-bots"), "{stderr}");
}

#[test]
fn gopass_entries_populate_bot_env_with_explicit_env_taking_precedence() {
    let env = Env::new();
    env.ok(&["new", "triage", "--", "claude"]);
    fs::write(
        env.bot_dir("triage").join("bot.toml"),
        r#"
command = ["claude"]

[env]
API_URL = "https://override.example"
STATIC = "yes"

[[gopass]]
entry = "bots/base"
password = "BASE_SECRET"
[gopass.map]
user = "API_USER"
url = "API_URL"

[[gopass]]
entry = "bots/extra"
password = "EXTRA_SECRET"
[gopass.map]
user = "API_USER"
"#,
    )
    .unwrap();
    env.gopass_entry(
        "bots/base",
        "base-pw\nuser: base-user\nurl: https://base.example\nignored: secret\n",
    );
    env.gopass_entry("bots/extra", "extra-pw\nuser: extra-user\n");

    env.ok(&["send", "triage", "hi"]);

    assert_eq!(
        env.gopass_calls(),
        vec![
            strings(&[
                "show",
                "--unsafe",
                "--noparsing",
                "--nofuzzysearch",
                "--nosync",
                "--",
                "bots/base",
            ]),
            strings(&[
                "show",
                "--unsafe",
                "--noparsing",
                "--nofuzzysearch",
                "--nosync",
                "--",
                "bots/extra",
            ]),
        ]
    );

    let run = &env.runs()[0];
    let dash = run.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(
        &run[dash + 1..dash + 8],
        &strings(&[
            "env",
            "API_URL=https://override.example",
            "API_USER=extra-user",
            "BASE_SECRET=base-pw",
            "EXTRA_SECRET=extra-pw",
            "STATIC=yes",
            "claude",
        ])
    );
    assert!(
        run.iter().all(|arg| !arg.contains("ignored")),
        "unmapped fields must not be exported: {run:?}"
    );
}

#[test]
fn show_displays_gopass_config_without_reading_secrets() {
    let env = Env::new();
    env.ok(&["new", "triage", "--", "claude"]);
    fs::write(
        env.bot_dir("triage").join("bot.toml"),
        r#"
command = ["claude"]

[[gopass]]
entry = "bots/slack"
password = "SLACK_TOKEN"
[gopass.map]
signing_secret = "SLACK_SIGNING_SECRET"
"#,
    )
    .unwrap();
    env.gopass_entry("bots/slack", "top-secret\nsigning_secret: shh\n");

    let text = env.ok(&["show", "triage"]);
    assert!(
        text.contains(
            "gopass   bots/slack (password -> SLACK_TOKEN, signing_secret -> SLACK_SIGNING_SECRET)"
        ),
        "{text}"
    );
    assert!(!text.contains("top-secret"), "{text}");
    assert!(!text.contains("shh"), "{text}");

    let json: serde_json::Value =
        serde_json::from_str(&env.ok(&["show", "triage", "--json"])).unwrap();
    assert_eq!(
        json["gopass"],
        serde_json::json!([{
            "entry": "bots/slack",
            "password": "SLACK_TOKEN",
            "map": { "signing_secret": "SLACK_SIGNING_SECRET" },
        }])
    );
    assert!(env.gopass_calls().is_empty());
}

#[test]
fn send_to_a_running_bot_does_not_call_gopass() {
    let env = Env::new();
    env.ok(&["new", "triage", "--", "claude"]);
    fs::write(
        env.bot_dir("triage").join("bot.toml"),
        "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\npassword = \"SLACK_TOKEN\"\n",
    )
    .unwrap();
    env.fixture("ls.json", &live("t5"));

    env.ok(&["send", "triage", "hi"]);
    assert!(env.gopass_calls().is_empty());
}

#[test]
fn a_missing_gopass_entry_or_field_fails_before_launching() {
    let env = Env::new();
    env.ok(&["new", "triage", "--", "claude"]);
    fs::write(
        env.bot_dir("triage").join("bot.toml"),
        "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/missing\"\npassword = \"TOKEN\"\n",
    )
    .unwrap();

    let stderr = env.fails(&["start", "triage"]);
    assert!(stderr.contains("bots/missing"), "{stderr}");
    assert!(env.runs().is_empty());

    env.gopass_entry("bots/missing", "pw\nother: value\n");
    fs::write(
        env.bot_dir("triage").join("bot.toml"),
        "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/missing\"\nmap = { token = \"TOKEN\" }\n",
    )
    .unwrap();
    let stderr = env.fails(&["start", "triage"]);
    assert!(stderr.contains("has no field \"token\""), "{stderr}");
    assert!(env.runs().is_empty());
}

#[test]
fn gopass_can_be_configured_with_hc_inbox_gopass() {
    let env = Env::new();
    env.ok(&["new", "triage", "--", "claude"]);
    fs::write(
        env.bot_dir("triage").join("bot.toml"),
        "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/api\"\npassword = \"API_KEY\"\n",
    )
    .unwrap();
    env.gopass_entry("bots/api", "from-env-path\n");

    let output = env
        .command(&["start", "triage"])
        .env("HC_INBOX_HC", env.path("fake/bin/hc"))
        .env("HC_INBOX_GOPASS", env.path("fake/bin/gopass"))
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        env.runs()[0]
            .windows(2)
            .any(|pair| pair == ["env", "API_KEY=from-env-path"]),
        "{:?}",
        env.runs()
    );
}
