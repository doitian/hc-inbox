//! Review requests, run in-place in the inbox's terminal with `plannotator-tui --gate`.
//!
//! File, folder and body reviews run `plannotator-tui <path> --gate --json --result-file <tmp>`
//! and write their JSON decision to `<tmp>` when the review closes. Diff reviews run
//! `plannotator-tui review [<scope>] --gate <repo>` with `PLANNOTATOR_TUI_DELIVER_CMD` set to a
//! helper in a private temporary folder, so every `Send` and `Approve` hands its text back to
//! `hc-inbox-tui` to post through `hc-inbox-server`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use hc_inbox_proto::{Message, ReviewRequest};
use serde::Deserialize;
use tempfile::TempDir;

use crate::pretty;

const SPOOL_POLL: Duration = Duration::from_millis(25);
const REVIEW_APPROVED: &str = "# Code Review\n\nCode review completed — no changes requested.";
const REVIEW_APPROVED_WITH_NOTES_PREFIX: &str = "# Code Review — Approved with Notes\n\n";

const CLEARED_ENV: &[&str] = &[
    "HC_TERMINAL_ID",
    "HERDR_ENV",
    "HERDR_PANE_ID",
    "HERDR_PLUGIN_CONTEXT_JSON",
    "REX_SESSION",
    "REX_BLOCK",
    "PLANNOTATOR_TUI_PI_PID",
    "PLANNOTATOR_TUI_REX_BLOCK",
    "PLANNOTATOR_TUI_REX_PID",
    "PLANNOTATOR_TUI_HC_TERMINAL",
    "PLANNOTATOR_TUI_HC_PID",
    "PLANNOTATOR_TUI_DELIVER_TO",
    "PLANNOTATOR_TUI_DELIVER_AGENT",
    "PLANNOTATOR_TUI_DELIVER_CMD",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capture {
    ResultFile(PathBuf),
    DeliverSpool { bin: PathBuf, spool: PathBuf },
}

/// How to start one review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The arguments after `plannotator-tui`.
    pub args: Vec<String>,
    pub capture: Capture,
}

pub fn launch(request: &ReviewRequest, dir: &Path, hc: Option<&Path>) -> Result<Launch, String> {
    match request {
        ReviewRequest::File { path, .. } => {
            let result_file = dir.join("result.json");
            let args = vec![
                file_arg(path),
                "--gate".into(),
                "--json".into(),
                "--result-file".into(),
                result_file.display().to_string(),
            ];
            Ok(Launch {
                args,
                capture: Capture::ResultFile(result_file),
            })
        }
        ReviewRequest::Diff {
            repo,
            base,
            commit,
            pr,
            staged,
            unstaged,
            uncommitted: _,
            terminal,
        } => {
            let repo_dir = match repo.as_deref().filter(|s| !s.is_empty()) {
                Some(dir) => dir.to_string(),
                None => {
                    let terminal = terminal
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "a diff review needs a repo".to_string())?;
                    let hc = hc.ok_or_else(|| {
                        format!("diff review has no repo and cannot query terminal {terminal}")
                    })?;
                    terminal_cwd(hc, terminal)?
                }
            };
            let mut args = vec!["review".to_string()];
            if let Some(base) = base {
                args.extend(["--base".into(), base.clone()]);
            } else if let Some(commit) = commit {
                args.extend(["--commit".into(), commit.clone()]);
            } else if let Some(pr) = pr {
                args.extend(["--pr".into(), pr.to_string()]);
            } else if *staged {
                args.push("--staged".into());
            } else if *unstaged {
                args.push("--unstaged".into());
            }
            args.push("--gate".into());
            args.push(repo_arg(&repo_dir));
            let (bin, spool) = write_deliver_helper(dir)
                .map_err(|err| format!("cannot prepare review delivery helper: {err}"))?;
            Ok(Launch {
                args,
                capture: Capture::DeliverSpool { bin, spool },
            })
        }
    }
}

fn file_arg(path: &str) -> String {
    let is_subcommand = matches!(
        path,
        "config" | "herdr" | "rex" | "hc" | "pi" | "last" | "review"
    );
    if !Path::new(path).is_absolute() && (path.starts_with('-') || is_subcommand) {
        format!("./{path}")
    } else {
        path.to_string()
    }
}

fn repo_arg(repo: &str) -> String {
    let looks_like_pr_or_flag = repo.starts_with('-')
        || repo.starts_with('#')
        || (!repo.is_empty() && repo.chars().all(|c| c.is_ascii_digit()));
    if !Path::new(repo).is_absolute() && looks_like_pr_or_flag {
        format!("./{repo}")
    } else {
        repo.to_string()
    }
}

fn terminal_cwd(hc: &Path, terminal: &str) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Info {
        cwd: Option<PathBuf>,
        foreground: Option<Foreground>,
    }
    #[derive(Deserialize)]
    struct Foreground {
        cwd: Option<PathBuf>,
    }
    let output = Command::new(hc)
        .args(["get", "--json", "--", terminal])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("cannot run {}: {err}", hc.display()))?;
    if !output.status.success() {
        return Err(format!("cannot find repository for terminal {terminal}"));
    }
    let info: Info = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("unreadable hc get output for {terminal}: {err}"))?;
    info.foreground
        .and_then(|fg| fg.cwd)
        .or(info.cwd)
        .map(|cwd| cwd.display().to_string())
        .ok_or_else(|| format!("terminal {terminal} reported no working directory"))
}

fn write_deliver_helper(dir: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let bin = dir.join("bin");
    let spool = dir.join("spool");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&spool)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let script = bin.join("hc-inbox");
        let body = "#!/bin/sh\n\
set -eu\n\
dir=$HC_INBOX_REVIEW_SPOOL\n\
n=0\n\
while [ -e \"$dir/$n.req\" ]; do n=$((n + 1)); done\n\
cat > \"$dir/$n.tmp\"\n\
mv \"$dir/$n.tmp\" \"$dir/$n.req\"\n\
while [ ! -e \"$dir/$n.res\" ]; do sleep 0.02; done\n\
code=$(sed -n '1p' \"$dir/$n.res\")\n\
if [ \"$code\" != \"0\" ]; then\n\
  sed '1d' \"$dir/$n.res\" >&2\n\
  exit \"$code\"\n\
fi\n";
        std::fs::write(&script, body)?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        let script = bin.join("hc-inbox.cmd");
        let body = "@echo off\r\n\
powershell -NoProfile -Command ^\r\n\
  \"$dir = $env:HC_INBOX_REVIEW_SPOOL; \" ^\r\n\
  \"$n = 0; while (Test-Path \\\"$dir\\$n.req\\\") { $n++ }; \" ^\r\n\
  \"$in = [Console]::In.ReadToEnd(); \" ^\r\n\
  \"[IO.File]::WriteAllText(\\\"$dir\\$n.tmp\\\", $in); \" ^\r\n\
  \"Move-Item \\\"$dir\\$n.tmp\\\" \\\"$dir\\$n.req\\\"; \" ^\r\n\
  \"while (-not (Test-Path \\\"$dir\\$n.res\\\")) { Start-Sleep -Milliseconds 20 }; \" ^\r\n\
  \"$lines = [IO.File]::ReadAllLines(\\\"$dir\\$n.res\\\"); \" ^\r\n\
  \"if ($lines[0] -ne '0') { [Console]::Error.WriteLine(($lines[1..($lines.Length-1)] -join \\\"`n\\\")); exit [int]$lines[0] }\"\r\n";
        std::fs::write(&script, body)?;
    }
    Ok((bin, spool))
}

/// A review ready to start: the launch, and the temporary folder holding its result file or
/// delivery spool and, for a message without a request, the body and payload it reviews.
#[derive(Debug)]
pub struct Review {
    pub id: String,
    pub version: u64,
    pub launch: Launch,
    _dir: TempDir,
}

/// The message's review request, or a file review of its body and payload when it has none.
pub fn prepare(message: &Message, hc: Option<&Path>) -> Result<Review, String> {
    let dir = tempfile::Builder::new()
        .prefix("hc-inbox-review")
        .tempdir()
        .map_err(|err| err.to_string())?;
    let request = match &message.review {
        Some(request) => request.clone(),
        None => {
            let path = dir.path().join(format!("{}.md", file_stem(&message.id)));
            std::fs::write(&path, body_document(message)).map_err(|err| err.to_string())?;
            ReviewRequest::File {
                path: path.display().to_string(),
                terminal: None,
            }
        }
    };
    let launch = launch(&request, dir.path(), hc)?;
    Ok(Review {
        id: message.id.clone(),
        version: message.version,
        launch,
        _dir: dir,
    })
}

fn file_stem(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The title on one line, the payload, and last the body, fenced as JSON when it is a JSON
/// object or array. A prose body may leave Markdown open at its end, such as a code fence
/// closed by the end of the file, so nothing generated follows it.
fn body_document(message: &Message) -> String {
    let title: Vec<&str> = message
        .title
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let mut document = format!("# {}\n", title.join(" "));
    let body = message.body.trim_end();
    let has_body = !body.trim().is_empty();
    if let Some(payload) = &message.payload {
        document.push_str("\n## Payload\n\n");
        document.push_str(&fenced_json(&pretty::payload(payload.get())));
        if has_body {
            document.push_str("\n## Body\n");
        }
    }
    if has_body {
        document.push('\n');
        match pretty::json_text(body) {
            Some(json) => document.push_str(&fenced_json(&json)),
            None => {
                document.push_str(body);
                document.push('\n');
            }
        }
    }
    document
}

/// A fence longer than any run of backticks in the JSON's strings, so none of them closes it.
fn fenced_json(json: &str) -> String {
    let longest = json.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}json\n{json}\n{fence}\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    Annotated,
    Dismissed,
}

/// The record `--result-file` receives: `{"decision": …, "feedback": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Decision {
    pub decision: Verdict,
    #[serde(default)]
    pub feedback: Option<String>,
}

/// What a finished file or body review does to its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Done, resolution answered, as the user's answer: those waiting on the message are told.
    Done,
    /// A reply with the feedback, then done.
    ReplyAndDone(String),
    /// A reply with the feedback; the message stays pending for a new version.
    Reply(String),
    Nothing,
}

pub fn outcome(decision: &Decision) -> Outcome {
    let feedback = decision
        .feedback
        .as_deref()
        .map(str::trim)
        .filter(|feedback| !feedback.is_empty())
        .map(str::to_string);
    match (decision.decision, feedback) {
        (Verdict::Dismissed, _) => Outcome::Nothing,
        (Verdict::Approved, None) => Outcome::Done,
        (Verdict::Approved, Some(feedback)) => Outcome::ReplyAndDone(feedback),
        (Verdict::Annotated, Some(feedback)) => Outcome::Reply(feedback),
        (Verdict::Annotated, None) => Outcome::Nothing,
    }
}

/// One send or approval emitted by `plannotator-tui review --gate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffAction {
    Reply(String),
    Approve { notes: Option<String> },
}

pub fn parse_diff_delivery(input: &str) -> Option<DiffAction> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == REVIEW_APPROVED {
        Some(DiffAction::Approve { notes: None })
    } else if trimmed.starts_with(REVIEW_APPROVED_WITH_NOTES_PREFIX.trim_end()) {
        Some(DiffAction::Approve {
            notes: Some(trimmed.to_string()),
        })
    } else {
        Some(DiffAction::Reply(trimmed.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeliverError {
    pub error: String,
    pub conflict: Option<Box<Message>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReviewEvent {
    Decided {
        id: String,
        version: u64,
        decision: Decision,
    },
    Synced {
        label: String,
        message: Box<Message>,
    },
    Closed {
        id: String,
    },
    Failed {
        id: String,
        error: String,
        conflict: Option<Box<Message>>,
        saved: Option<Box<Message>>,
    },
}

fn command(program: &Path, launch: &Launch) -> Command {
    let mut command = Command::new(program);
    command
        .args(&launch.args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    for var in CLEARED_ENV {
        command.env_remove(var);
    }
    if let Capture::DeliverSpool { bin, spool } = &launch.capture {
        let mut paths = vec![bin.clone()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            command.env("PATH", joined);
        }
        command.env("HC_INBOX_REVIEW_SPOOL", spool);
        command.env("PLANNOTATOR_TUI_DELIVER_CMD", "hc-inbox");
    }
    command
}

/// Runs `review` synchronously in the caller's terminal and returns its outcome.
pub fn run(
    program: &Path,
    review: Review,
    mut deliver: impl FnMut(DiffAction) -> Result<Message, DeliverError>,
) -> ReviewEvent {
    let id = review.id.clone();
    let version = review.version;
    let failed = |error: String, saved: Option<Message>| ReviewEvent::Failed {
        id: id.clone(),
        error,
        conflict: None,
        saved: saved.map(Box::new),
    };
    let mut child = match command(program, &review.launch).spawn() {
        Ok(child) => child,
        Err(err) => return failed(format!("cannot run {}: {err}", program.display()), None),
    };
    let stderr_pipe = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = io::Read::read_to_end(&mut pipe, &mut bytes);
        }
        bytes
    });

    match &review.launch.capture {
        Capture::ResultFile(result_file) => {
            let status = match child.wait() {
                Ok(status) => status,
                Err(err) => return failed(format!("waiting for plannotator-tui: {err}"), None),
            };
            let stderr = stderr_reader.join().unwrap_or_default();
            if !status.success() {
                return failed(launcher_error(&stderr, status), None);
            }
            match std::fs::read_to_string(result_file) {
                Ok(text) => match serde_json::from_str(text.trim()) {
                    Ok(decision) => ReviewEvent::Decided {
                        id,
                        version,
                        decision,
                    },
                    Err(err) => failed(format!("unreadable review result: {err}"), None),
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => ReviewEvent::Closed { id },
                Err(err) => failed(format!("cannot read the review result: {err}"), None),
            }
        }
        Capture::DeliverSpool { spool, .. } => {
            let mut state = SpoolState::default();
            let status = loop {
                state.drain(spool, &mut deliver);
                match child.try_wait() {
                    Ok(Some(status)) => break status,
                    Ok(None) => std::thread::sleep(SPOOL_POLL),
                    Err(err) => {
                        return failed(
                            format!("waiting for plannotator-tui: {err}"),
                            state.last_saved,
                        );
                    }
                }
            };
            state.drain(spool, &mut deliver);
            let stderr = stderr_reader.join().unwrap_or_default();
            if !status.success() {
                return failed(launcher_error(&stderr, status), state.last_saved);
            }
            if let Some(err) = state.last_error {
                return ReviewEvent::Failed {
                    id,
                    error: err.error,
                    conflict: err.conflict,
                    saved: state.last_saved.map(Box::new),
                };
            }
            match state.last_saved {
                Some(message) => {
                    let label = match (state.approved, state.sent_notes) {
                        (true, true) => "Approved with notes; marked done",
                        (true, false) => "Approved; marked done",
                        (false, _) => "Changes requested; replied, still pending",
                    };
                    ReviewEvent::Synced {
                        label: label.into(),
                        message: Box::new(message),
                    }
                }
                None => ReviewEvent::Closed { id },
            }
        }
    }
}

#[derive(Default)]
struct SpoolState {
    next: usize,
    last_saved: Option<Message>,
    sent_notes: bool,
    approved: bool,
    last_error: Option<DeliverError>,
}

impl SpoolState {
    fn drain(
        &mut self,
        spool: &Path,
        deliver: &mut impl FnMut(DiffAction) -> Result<Message, DeliverError>,
    ) {
        loop {
            let req = spool.join(format!("{}.req", self.next));
            let Ok(content) = std::fs::read_to_string(&req) else {
                break;
            };
            let res_body = match parse_diff_delivery(&content) {
                None => "0\n".to_string(),
                Some(action) => {
                    let has_notes = matches!(
                        &action,
                        DiffAction::Reply(_) | DiffAction::Approve { notes: Some(_) }
                    );
                    let is_approve = matches!(&action, DiffAction::Approve { .. });
                    match deliver(action) {
                        Ok(message) => {
                            self.sent_notes |= has_notes;
                            self.approved |= is_approve;
                            self.last_saved = Some(message);
                            self.last_error = None;
                            "0\n".to_string()
                        }
                        Err(err) => {
                            let body = format!("1\n{}\n", err.error);
                            self.last_error = Some(err);
                            body
                        }
                    }
                }
            };
            let tmp = spool.join(format!("{}.res.tmp", self.next));
            let res = spool.join(format!("{}.res", self.next));
            if std::fs::write(&tmp, res_body).is_ok() {
                let _ = std::fs::rename(&tmp, &res);
            }
            self.next += 1;
        }
    }
}

fn launcher_error(stderr: &[u8], status: std::process::ExitStatus) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let message = stderr
        .lines()
        .map(|line| {
            line.trim_start_matches("plannotator_tui: ")
                .trim_start_matches("plannotator-tui: ")
                .trim()
        })
        .find(|line| !line.is_empty());
    match message {
        Some(message) => message.to_string(),
        None => format!("plannotator-tui failed ({status})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(value: serde_json::Value) -> ReviewRequest {
        serde_json::from_value(value).unwrap()
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_file_review_uses_direct_gate_with_json_result_file() {
        let dir = tempfile::tempdir().unwrap();
        let expected_result = dir.path().join("result.json");
        let open = launch(
            &request(json!({ "kind": "file", "path": "/work/plan.md" })),
            dir.path(),
            None,
        )
        .unwrap();
        assert_eq!(
            open.args,
            strings(&[
                "/work/plan.md",
                "--gate",
                "--json",
                "--result-file",
                &expected_result.display().to_string(),
            ])
        );
        assert_eq!(open.capture, Capture::ResultFile(expected_result));

        let subcommand_named = launch(
            &request(json!({ "kind": "file", "path": "review" })),
            dir.path(),
            None,
        )
        .unwrap();
        assert_eq!(subcommand_named.args[0], "./review");
    }

    #[test]
    fn the_command_clears_ambient_agent_delivery_variables() {
        let dir = tempfile::tempdir().unwrap();
        let file_launch = launch(
            &request(json!({ "kind": "file", "path": "/work/plan.md" })),
            dir.path(),
            None,
        )
        .unwrap();
        let cmd = command(Path::new("plannotator-tui"), &file_launch);
        for key in ["HC_TERMINAL_ID", "HERDR_ENV", "HERDR_PLUGIN_CONTEXT_JSON"] {
            assert!(
                cmd.get_envs().any(|(k, v)| k == key && v.is_none()),
                "missing env_remove for {key}"
            );
        }

        let diff_launch = launch(
            &request(json!({ "kind": "diff", "repo": "/work/app", "uncommitted": true })),
            dir.path(),
            None,
        )
        .unwrap();
        let diff_cmd = command(Path::new("plannotator-tui"), &diff_launch);
        assert!(
            diff_cmd
                .get_envs()
                .any(|(k, v)| k == "PLANNOTATOR_TUI_DELIVER_CMD"
                    && v == Some(std::ffi::OsStr::new("hc-inbox")))
        );
    }

    #[test]
    fn a_diff_review_names_its_scope_and_repo() {
        let cases = [
            (json!({ "base": "main" }), vec!["--base", "main"]),
            (json!({ "commit": "abc1" }), vec!["--commit", "abc1"]),
            (json!({ "pr": 12 }), vec!["--pr", "12"]),
            (json!({ "staged": true }), vec!["--staged"]),
            (json!({ "unstaged": true }), vec!["--unstaged"]),
            (json!({ "uncommitted": true }), vec![]),
        ];
        for (scope, flags) in cases {
            let dir = tempfile::tempdir().unwrap();
            let mut value = json!({ "kind": "diff", "repo": "/work/app" });
            value
                .as_object_mut()
                .unwrap()
                .extend(scope.as_object().unwrap().clone());
            let diff = launch(&request(value), dir.path(), None).unwrap();
            let mut expected = strings(&["review"]);
            expected.extend(strings(&flags));
            expected.extend(strings(&["--gate", "/work/app"]));
            assert_eq!(diff.args, expected);
            assert!(matches!(diff.capture, Capture::DeliverSpool { .. }));
        }

        let dir = tempfile::tempdir().unwrap();
        let numeric = launch(
            &request(json!({ "kind": "diff", "repo": "123", "uncommitted": true })),
            dir.path(),
            None,
        )
        .unwrap();
        assert_eq!(numeric.args.last().unwrap(), "./123");
    }

    #[test]
    fn a_message_without_a_request_reviews_its_body() {
        let message: Message = serde_json::from_value(json!({
            "id": "msg_1", "version": 1, "status": "pending", "source": "api",
            "title": "Plan", "body": "Step one",
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        let review = prepare(&message, None).unwrap();
        let path = PathBuf::from(&review.launch.args[0]);
        assert_eq!(review.launch.args[1], "--gate");
        assert_eq!(review.launch.args[2], "--json");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Plan\n\nStep one\n"
        );
        let Capture::ResultFile(result) = &review.launch.capture else {
            panic!("expected ResultFile");
        };
        assert!(!result.exists() && result.parent().unwrap().is_dir());
        let result = result.clone();
        drop(review);
        assert!(
            !path.exists() && !result.exists(),
            "the folder goes with the review"
        );
    }

    #[test]
    fn the_review_document_adds_the_payload_before_an_indented_json_body() {
        let message: Message = serde_json::from_str(
            r#"{"id":"msg_1","version":1,"status":"pending","source":"api","title":"Run",
                "body":"{\"ok\":false}",
                "payload":"{\"n\":18446744073709551617,\"s\":\"```\"}",
                "created":"2026-01-02T03:04:05Z","updated":"2026-01-02T03:04:05Z"}"#,
        )
        .unwrap();
        assert_eq!(
            body_document(&message),
            "# Run\n\n## Payload\n\n\
             ````json\n{\n  \"n\": 18446744073709551617,\n  \"s\": \"```\"\n}\n````\n\n\
             ## Body\n\n```json\n{\n  \"ok\": false\n}\n```\n"
        );

        let mut open_fence = message.clone();
        open_fence.title = "Build\n```".into();
        open_fence.body = "```text\npartial log".into();
        assert_eq!(
            body_document(&open_fence),
            "# Build ```\n\n## Payload\n\n\
             ````json\n{\n  \"n\": 18446744073709551617,\n  \"s\": \"```\"\n}\n````\n\n\
             ## Body\n\n```text\npartial log\n",
            "a fence the body leaves open, or a title of several lines, can't take in the payload"
        );

        let mut prose = message.clone();
        prose.body = "Step one".into();
        prose.payload = None;
        assert_eq!(body_document(&prose), "# Run\n\nStep one\n");

        let mut payload_only = message;
        payload_only.body = String::new();
        payload_only.payload = Some(hc_inbox_proto::Payload::from_json("[1]").unwrap());
        assert_eq!(
            body_document(&payload_only),
            "# Run\n\n## Payload\n\n```json\n[\n  1\n]\n```\n"
        );
    }

    #[test]
    fn decisions_parse_from_the_result_record() {
        let decision: Decision =
            serde_json::from_str(r#"{"decision":"annotated","feedback":"1. fix it"}"#).unwrap();
        assert_eq!(decision.decision, Verdict::Annotated);
        let bare: Decision = serde_json::from_str(r#"{"decision":"approved"}"#).unwrap();
        assert_eq!(bare.feedback, None);
    }

    #[test]
    fn diff_deliveries_distinguish_bare_approval_approval_with_notes_and_feedback() {
        assert_eq!(
            parse_diff_delivery(REVIEW_APPROVED),
            Some(DiffAction::Approve { notes: None })
        );
        let with_notes = format!(
            "{REVIEW_APPROVED_WITH_NOTES_PREFIX}Review directory: /app\n\n# Code Review Feedback\n\n## a.rs:1\n\nnit"
        );
        assert_eq!(
            parse_diff_delivery(&with_notes),
            Some(DiffAction::Approve {
                notes: Some(with_notes)
            })
        );
        assert_eq!(
            parse_diff_delivery("# Code Review Feedback\n\n1. fix this"),
            Some(DiffAction::Reply(
                "# Code Review Feedback\n\n1. fix this".into()
            ))
        );
        assert_eq!(parse_diff_delivery("  \n"), None);
    }

    #[test]
    fn outcomes_follow_the_design() {
        let decision = |verdict, feedback: Option<&str>| Decision {
            decision: verdict,
            feedback: feedback.map(str::to_string),
        };
        assert_eq!(outcome(&decision(Verdict::Approved, None)), Outcome::Done);
        assert_eq!(
            outcome(&decision(Verdict::Approved, Some("nit"))),
            Outcome::ReplyAndDone("nit".into())
        );
        assert_eq!(
            outcome(&decision(Verdict::Annotated, Some("fix"))),
            Outcome::Reply("fix".into())
        );
        assert_eq!(
            outcome(&decision(Verdict::Annotated, None)),
            Outcome::Nothing
        );
        assert_eq!(
            outcome(&decision(Verdict::Dismissed, None)),
            Outcome::Nothing
        );
    }

    #[cfg(unix)]
    #[test]
    fn launcher_errors_lose_the_program_prefix() {
        let status = Command::new("false").status().unwrap();
        assert_eq!(
            launcher_error(b"plannotator_tui: no such file or folder\n", status),
            "no such file or folder"
        );
        assert!(launcher_error(b"", status).starts_with("plannotator-tui failed"));
    }
}
