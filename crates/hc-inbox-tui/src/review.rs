//! Review requests, handed to plannotator-tui's hc launchers.
//!
//! `plannotator-tui hc open|review|last` start the review in a terminal of its own and exit as
//! soon as it is on screen, printing nothing. Only `hc open --gate --result-file` reports how the
//! review ended, by writing a JSON record to that file when it does. So a file review is waited
//! on through its result file, and a diff or last review is done once its launcher succeeds: the
//! review sends its feedback straight to the agent in `terminal`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hc_inbox_proto::{Message, ReviewRequest};
use serde::Deserialize;
use tempfile::TempDir;

const RESULT_POLL: Duration = Duration::from_millis(250);

/// How to start one review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The arguments after `plannotator-tui`.
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Where the review writes its decision; only file reviews have one.
    pub result_file: Option<PathBuf>,
    /// The agent the review sends its feedback to.
    pub terminal: Option<String>,
}

pub fn launch(request: &ReviewRequest, result_file: &Path) -> Launch {
    let mut args: Vec<String> = vec!["hc".into()];
    let (cwd, result, terminal) = match request {
        ReviewRequest::File { path, terminal } => {
            args.extend([
                "open".into(),
                path.clone(),
                "--gate".into(),
                "--result-file".into(),
                result_file.display().to_string(),
            ]);
            (None, Some(result_file.to_path_buf()), terminal)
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
            args.push("review".into());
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
            (repo.as_ref().map(PathBuf::from), None, terminal)
        }
        ReviewRequest::Last { terminal, session } => {
            args.extend(["last".into(), "--terminal".into(), terminal.clone()]);
            if let Some(session) = session {
                args.extend(["--session".into(), session.clone()]);
            }
            return Launch {
                args,
                cwd: None,
                result_file: None,
                terminal: Some(terminal.clone()),
            };
        }
    };
    if let Some(terminal) = terminal {
        args.extend(["--terminal".into(), terminal.clone()]);
    }
    Launch {
        args,
        cwd,
        result_file: result,
        terminal: terminal.clone(),
    }
}

/// A review ready to start: the launch, and the folder holding its result file and, for a
/// message without a request, the body it reviews. The folder goes when the review is dropped.
#[derive(Debug)]
pub struct Review {
    pub id: String,
    pub launch: Launch,
    _dir: TempDir,
}

/// The message's review request, or a file review of its body when it has none.
pub fn prepare(message: &Message) -> io::Result<Review> {
    let dir = tempfile::Builder::new()
        .prefix("hc-inbox-review")
        .tempdir()?;
    let request = match &message.review {
        Some(request) => request.clone(),
        None => {
            let path = dir.path().join(format!("{}.md", file_stem(&message.id)));
            std::fs::write(&path, body_document(message))?;
            ReviewRequest::File {
                path: path.display().to_string(),
                terminal: None,
            }
        }
    };
    Ok(Review {
        id: message.id.clone(),
        launch: launch(&request, &dir.path().join("result.json")),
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

fn body_document(message: &Message) -> String {
    format!(
        "# {}\n\n{}\n",
        message.title.trim(),
        message.body.trim_end()
    )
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

/// What a finished review does to its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Done, resolution answered.
    Done,
    /// A reply with the feedback, then done.
    ReplyAndDone(String),
    /// A reply with the feedback; the message stays pending for a new version.
    Reply(String),
    Nothing,
}

/// `decision` is `None` when the review reports none (diff and last reviews). When `direct`,
/// the review delivered its feedback to the agent itself and the message only records that the
/// review happened.
pub fn outcome(decision: Option<&Decision>, direct: bool) -> Outcome {
    let Some(decision) = decision else {
        return Outcome::Done;
    };
    let feedback = decision
        .feedback
        .as_deref()
        .map(str::trim)
        .filter(|feedback| !feedback.is_empty())
        .map(str::to_string);
    match (decision.decision, direct, feedback) {
        (Verdict::Dismissed, ..) => Outcome::Nothing,
        (_, true, _) => Outcome::Done,
        (Verdict::Approved, false, None) => Outcome::Done,
        (Verdict::Approved, false, Some(feedback)) => Outcome::ReplyAndDone(feedback),
        (Verdict::Annotated, false, Some(feedback)) => Outcome::Reply(feedback),
        (Verdict::Annotated, false, None) => Outcome::Nothing,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewEvent {
    /// The launcher put the review on screen. `waits` says a decision will follow;
    /// `notice` is what the launcher printed, such as how to attach when no window showed it.
    Opened {
        id: String,
        waits: bool,
        notice: Option<String>,
    },
    Decided {
        id: String,
        decision: Decision,
        direct: bool,
    },
    Failed {
        id: String,
        error: String,
    },
}

/// Starts the review with `program` and reports how it goes, until it ends or `cancel` is set.
pub fn run(
    program: &Path,
    review: Review,
    cancel: &Arc<AtomicBool>,
    mut report: impl FnMut(ReviewEvent),
) {
    let id = review.id.clone();
    let failed = |error: String| ReviewEvent::Failed {
        id: id.clone(),
        error,
    };
    let mut command = Command::new(program);
    command
        .args(&review.launch.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = review.launch.cwd.as_deref().filter(|cwd| cwd.is_dir()) {
        command.current_dir(cwd);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(err) => return report(failed(format!("cannot run {}: {err}", program.display()))),
    };
    if !output.status.success() {
        return report(failed(launcher_error(&output.stderr, output.status)));
    }
    let notice = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let result_file = review.launch.result_file.clone();
    report(ReviewEvent::Opened {
        id: id.clone(),
        waits: result_file.is_some(),
        notice: (!notice.is_empty()).then_some(notice),
    });
    let Some(result_file) = result_file else {
        return;
    };
    let direct = review.launch.terminal.is_some();
    while !cancel.load(Ordering::Relaxed) {
        match std::fs::read_to_string(&result_file) {
            Ok(text) => {
                return report(match serde_json::from_str(text.trim()) {
                    Ok(decision) => ReviewEvent::Decided {
                        id,
                        decision,
                        direct,
                    },
                    Err(err) => failed(format!("unreadable review result: {err}")),
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => std::thread::sleep(RESULT_POLL),
            Err(err) => return report(failed(format!("cannot read the review result: {err}"))),
        }
    }
}

fn launcher_error(stderr: &[u8], status: std::process::ExitStatus) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let message = stderr
        .lines()
        .map(|line| line.trim_start_matches("plannotator_tui: ").trim())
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
    fn a_file_review_is_gated_with_a_result_file() {
        let result = Path::new("/tmp/r/result.json");
        let open = launch(
            &request(json!({ "kind": "file", "path": "/work/plan.md" })),
            result,
        );
        assert_eq!(
            open.args,
            strings(&[
                "hc",
                "open",
                "/work/plan.md",
                "--gate",
                "--result-file",
                "/tmp/r/result.json"
            ])
        );
        assert_eq!(open.result_file.as_deref(), Some(result));
        assert_eq!(open.terminal, None);

        let direct = launch(
            &request(json!({ "kind": "file", "path": "/work/plan.md", "terminal": "t12" })),
            result,
        );
        assert!(direct.args.ends_with(&strings(&["--terminal", "t12"])));
        assert_eq!(direct.terminal.as_deref(), Some("t12"));
    }

    #[test]
    fn a_diff_review_names_its_scope_and_runs_in_the_repo() {
        let result = Path::new("/tmp/r/result.json");
        let cases = [
            (json!({ "base": "main" }), vec!["--base", "main"]),
            (json!({ "commit": "abc1" }), vec!["--commit", "abc1"]),
            (json!({ "pr": 12 }), vec!["--pr", "12"]),
            (json!({ "staged": true }), vec!["--staged"]),
            (json!({ "unstaged": true }), vec!["--unstaged"]),
            (json!({ "uncommitted": true }), vec![]),
        ];
        for (scope, flags) in cases {
            let mut value = json!({ "kind": "diff", "repo": "/work/app", "terminal": "t12" });
            value
                .as_object_mut()
                .unwrap()
                .extend(scope.as_object().unwrap().clone());
            let diff = launch(&request(value), result);
            let mut expected = strings(&["hc", "review"]);
            expected.extend(strings(&flags));
            expected.extend(strings(&["--gate", "--terminal", "t12"]));
            assert_eq!(diff.args, expected);
            assert_eq!(diff.cwd.as_deref(), Some(Path::new("/work/app")));
            assert_eq!(diff.result_file, None, "hc review reports no decision");
        }
    }

    #[test]
    fn a_last_review_takes_no_gate() {
        let last = launch(
            &request(json!({ "kind": "last", "terminal": "t12", "session": "/s.jsonl" })),
            Path::new("/tmp/r/result.json"),
        );
        assert_eq!(
            last.args,
            strings(&["hc", "last", "--terminal", "t12", "--session", "/s.jsonl"])
        );
        assert_eq!(last.result_file, None);
        assert_eq!(last.terminal.as_deref(), Some("t12"));
    }

    #[test]
    fn a_message_without_a_request_reviews_its_body() {
        let message: Message = serde_json::from_value(json!({
            "id": "msg_1", "version": 1, "status": "pending", "source": "api",
            "title": "Plan", "body": "Step one",
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        let review = prepare(&message).unwrap();
        let path = PathBuf::from(&review.launch.args[2]);
        assert_eq!(review.launch.args[1], "open");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# Plan\n\nStep one\n"
        );
        let result = review.launch.result_file.clone().unwrap();
        assert!(!result.exists() && result.parent().unwrap().is_dir());
        drop(review);
        assert!(!path.exists(), "the folder goes with the review");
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
    fn outcomes_follow_the_design() {
        let decision = |verdict, feedback: Option<&str>| Decision {
            decision: verdict,
            feedback: feedback.map(str::to_string),
        };
        assert_eq!(outcome(None, true), Outcome::Done);
        assert_eq!(outcome(None, false), Outcome::Done);
        assert_eq!(
            outcome(Some(&decision(Verdict::Annotated, Some("x"))), true),
            Outcome::Done
        );
        assert_eq!(
            outcome(Some(&decision(Verdict::Dismissed, None)), true),
            Outcome::Nothing
        );
        assert_eq!(
            outcome(Some(&decision(Verdict::Approved, None)), false),
            Outcome::Done
        );
        assert_eq!(
            outcome(Some(&decision(Verdict::Approved, Some("nit"))), false),
            Outcome::ReplyAndDone("nit".into())
        );
        assert_eq!(
            outcome(Some(&decision(Verdict::Annotated, Some("fix"))), false),
            Outcome::Reply("fix".into())
        );
        assert_eq!(
            outcome(Some(&decision(Verdict::Dismissed, None)), false),
            Outcome::Nothing
        );
    }

    #[test]
    fn launcher_errors_lose_the_program_prefix() {
        let status = Command::new("false").status().unwrap();
        assert_eq!(
            launcher_error(b"plannotator_tui: no hc terminal\n", status),
            "no hc terminal"
        );
        assert!(launcher_error(b"", status).starts_with("plannotator-tui failed"));
    }
}
