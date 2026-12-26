use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use hc_inbox_proto::{
    Address, AddressKind, AnswerRequest, Client, Endpoint, HistoryEvent, Message, PublishRequest,
    Resolution, Status,
};
use hc_inbox_server::{Config, Server};
use hc_inbox_tui::app::{App, Effect};
use hc_inbox_tui::worker::{self, Job, Request, Update};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::oneshot;

/// `s.sock` in `dir`, or on Windows a pipe named after it.
fn socket_in(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        let name = dir.file_name().unwrap().to_string_lossy();
        PathBuf::from(format!(r"\\.\pipe\hc-inbox-test-{name}"))
    } else {
        dir.join("s.sock")
    }
}

const WAIT: Duration = Duration::from_secs(10);

struct TestServer {
    #[cfg_attr(not(unix), allow(dead_code))]
    dir: tempfile::TempDir,
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
}

impl TestServer {
    async fn start() -> Self {
        Self::start_with(|_| ("/usr/bin/false".into(), "/usr/bin/false".into())).await
    }

    /// `programs` gives the hc and hc-bot the server delivers with, made in the server's folder.
    async fn start_with(programs: impl FnOnce(&Path) -> (PathBuf, PathBuf)) -> Self {
        let dir = tempfile::Builder::new().prefix("hct").tempdir().unwrap();
        let (hc, hc_bot) = programs(dir.path());
        let config = Config {
            socket: Some(socket_in(dir.path())),
            db: Some(dir.path().join("inbox.redb")),
            hc: Some(hc),
            hc_bot: Some(hc_bot),
            ..Default::default()
        };
        let server = Server::bind(&config).await.unwrap();
        let socket = server.socket_path().to_path_buf();
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            dir,
            socket,
            stop: Some(stop),
        }
    }

    fn endpoint(&self) -> Endpoint {
        Endpoint::Local(self.socket.clone())
    }

    fn client(&self) -> Client {
        Client::new(self.endpoint())
    }

    async fn publish(&self, request: PublishRequest) -> Message {
        self.client().publish(&request).await.unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn pending(title: &str) -> PublishRequest {
    PublishRequest {
        title: title.into(),
        status: Some(Status::Pending),
        ..Default::default()
    }
}

async fn next(updates: &Arc<std::sync::Mutex<Receiver<Update>>>) -> Update {
    let updates = updates.clone();
    tokio::task::spawn_blocking(move || updates.lock().unwrap().recv_timeout(WAIT).unwrap())
        .await
        .unwrap()
}

fn shared(receiver: Receiver<Update>) -> Arc<std::sync::Mutex<Receiver<Update>>> {
    Arc::new(std::sync::Mutex::new(receiver))
}

#[tokio::test(flavor = "multi_thread")]
async fn follow_loads_the_inbox_then_streams_changes() {
    let server = TestServer::start().await;
    let first = server.publish(pending("first")).await;
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::follow(endpoint, send));
    let updates = shared(receive);

    let Update::Connected(messages) = next(&updates).await else {
        panic!("the inbox loads first");
    };
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, first.id);

    let second = server.publish(pending("second")).await;
    let Update::Event(event) = next(&updates).await else {
        panic!("then changes stream in");
    };
    assert_eq!(event.message().unwrap().id, second.id);
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_report_saves_and_conflicts() {
    let server = TestServer::start().await;
    let message = server.publish(pending("deploy")).await;
    let (jobs, queued) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
    let updates = shared(receive);

    let stale = Job {
        ticket: None,
        id: message.id.clone(),
        label: "Marked done".into(),
        request: Request::Answer(AnswerRequest {
            if_version: Some(message.version + 5),
            answers: Vec::new(),
            done: true,
            dismiss: false,
        }),
    };
    jobs.send(stale).unwrap();
    let Update::Rejected { current, .. } = next(&updates).await else {
        panic!("a stale version is rejected");
    };
    assert_eq!(current.unwrap().version, message.version);

    let reply = |if_version| Job {
        ticket: None,
        id: message.id.clone(),
        label: "Replied".into(),
        request: Request::Reply {
            reply: hc_inbox_proto::ReplyRequest {
                text: Some("nit".into()),
                ..Default::default()
            },
            if_version,
            finish: true,
        },
    };
    jobs.send(reply(message.version + 1)).unwrap();
    let Update::Rejected { current, .. } = next(&updates).await else {
        panic!("a reply to a version the message is not at is rejected");
    };
    assert_eq!(current.unwrap().version, message.version);
    let unreplied = server.client().get(&message.id).await.unwrap();
    assert_eq!(unreplied.history.len(), 1, "nothing was posted");

    jobs.send(reply(message.version)).unwrap();
    let Update::Saved { message: saved, .. } = next(&updates).await else {
        panic!("the reply and the finish are saved");
    };
    assert_eq!(saved.status, Status::Done);
    assert_eq!(saved.resolution, Some(Resolution::Answered));
}

fn dismiss(id: &str, if_version: u64) -> Job {
    Job {
        ticket: None,
        id: id.into(),
        label: "Dismissed".into(),
        request: Request::Dismiss { if_version },
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn x_dismisses_as_the_users_answer() {
    let server = TestServer::start().await;
    let message = server.publish(pending("deploy")).await;
    let (jobs, queued) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
    let updates = shared(receive);

    jobs.send(dismiss(&message.id, message.version + 5))
        .unwrap();
    let Update::Rejected { current, .. } = next(&updates).await else {
        panic!("a stale version is rejected");
    };
    assert_eq!(current.unwrap().version, message.version);
    let untouched = server.client().get(&message.id).await.unwrap();
    assert_eq!(
        untouched.status,
        Status::Pending,
        "a conflict is no reason to dismiss another way"
    );

    jobs.send(dismiss(&message.id, message.version)).unwrap();
    let Update::Saved { message: saved, .. } = next(&updates).await else {
        panic!("the dismissal is saved");
    };
    assert_eq!(saved.status, Status::Done);
    assert_eq!(saved.resolution, Some(Resolution::Dismissed));
    let stored = server.client().get(&message.id).await.unwrap();
    assert_eq!(
        stored.history.last().unwrap().event,
        HistoryEvent::Answered {
            answers: vec![],
            done: true,
            dismissed: true
        }
    );
}

/// Dismissing on an older server. It is faked with a std Unix socket listener, so this runs on Unix
/// only.
#[cfg(unix)]
mod before_dismiss {
    use super::*;

    /// A server from before `dismiss`, at `socket`: it drops that key, so it refuses the dismissal as an answer that
    /// neither answers nor finishes, and it applies a `PATCH`. Each request is logged as its first line and its body.
    fn old_server(socket: &Path, patched: &Message) -> Arc<std::sync::Mutex<Vec<String>>> {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = log.clone();
        let patched = serde_json::to_string(patched).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    let header = header.trim().to_ascii_lowercase();
                    if header.is_empty() {
                        break;
                    }
                    if let Some(value) = header.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let (status, answer) = if request.starts_with("PATCH ") {
                    ("200 OK", patched.clone())
                } else {
                    (
                        "422 Unprocessable Entity",
                        r#"{"error":"no answers"}"#.to_string(),
                    )
                };
                seen.lock().unwrap().push(format!(
                    "{} {}",
                    request.trim(),
                    String::from_utf8(body).unwrap()
                ));
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        log
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn x_still_dismisses_on_a_server_from_before_dismiss() {
        let server = TestServer::start().await;
        let mut dismissed = server.publish(pending("deploy")).await;
        dismissed.status = Status::Done;
        dismissed.resolution = Some(Resolution::Dismissed);
        let socket = server.dir.path().join("old.sock");
        let requests = old_server(&socket, &dismissed);

        let (jobs, queued) = mpsc::channel();
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || worker::serve_jobs(Endpoint::Local(socket), queued, send));
        let updates = shared(receive);
        jobs.send(dismiss(&dismissed.id, 7)).unwrap();
        let Update::Saved { message: saved, .. } = next(&updates).await else {
            panic!("the dismissal is saved");
        };
        assert_eq!(saved.resolution, Some(Resolution::Dismissed));

        let path = format!("/v1/messages/{}", dismissed.id);
        assert_eq!(
            *requests.lock().unwrap(),
            [
                format!(
                    r#"POST {path}/answers HTTP/1.1 {{"if_version":7,"answers":[],"done":false,"dismiss":true}}"#
                ),
                format!(
                    r#"PATCH {path} HTTP/1.1 {{"if_version":7,"ops":[{{"set_status":"done"}},{{"set_resolution":"dismissed"}}]}}"#
                ),
            ],
            "the PATCH that dismissed before, at the same version"
        );
    }
}

/// The chat box, against fake hc and hc-bot programs. They are shell scripts, so these run on Unix
/// only.
#[cfg(unix)]
mod chat {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A program at `path` that appends its arguments, and its input when `stdin` is set, to `log`.
    fn recorder(path: &Path, log: &Path, stdin: bool) -> PathBuf {
        let input = if stdin { "; cat" } else { "" };
        let script = format!(
            "#!/bin/sh\n{{ echo \"$*\"{input}; echo; }} >> '{}'\n",
            log.display()
        );
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_path_buf()
    }

    async fn wait_for(log: &Path, text: &str) -> String {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let read = std::fs::read_to_string(log).unwrap_or_default();
            if read.contains(text) || std::time::Instant::now() > deadline {
                return read;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_chat_box_sends_one_message_to_every_recipient() {
        let server = TestServer::start_with(|dir| {
            (
                recorder(&dir.join("hc"), &dir.join("hc.log"), false),
                recorder(&dir.join("hc-bot"), &dir.join("hc-bot.log"), true),
            )
        })
        .await;
        let (jobs, queued) = mpsc::channel();
        let (send, receive) = mpsc::channel();
        let endpoint = server.endpoint();
        std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
        let updates = shared(receive);

        let mut app = App::new(false);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        app.update(Update::Agents(Ok(serde_json::from_value(
            serde_json::json!([
                { "address": "t7", "name": "fix-login", "status": "idle" },
                { "address": "t9", "bot": "triage" }
            ]),
        )
        .unwrap())));
        let mut effect = None;
        for c in "@login\n@triage\nship it\n".chars() {
            let code = if c == '\n' {
                KeyCode::Enter
            } else {
                KeyCode::Char(c)
            };
            effect = app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
        let Some(Effect::Job(job)) = effect else {
            panic!("enter sends the text");
        };
        jobs.send(job).unwrap();
        let Update::Sent {
            result: Ok(message),
            ..
        } = next(&updates).await
        else {
            panic!("the message is published");
        };
        assert_eq!(message.status, Status::Done);
        assert_eq!(message.resolution, None);
        assert_eq!(message.body, "ship it");
        assert_eq!(message.subscribers.len(), 3, "the user and both recipients");

        let hc = wait_for(&server.dir.path().join("hc.log"), "ship it").await;
        assert!(hc.contains("send --json -- t7"), "{hc}");
        let bot = wait_for(&server.dir.path().join("hc-bot.log"), "ship it").await;
        assert!(bot.contains("send triage -"), "{bot}");
    }
}

/// An app with the chat box open, `t7` picked, and the job of sending `text` to it.
fn chat_to_t7(text: &str) -> (App, Job) {
    let mut app = App::new(false);
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
    app.update(Update::Agents(Ok(serde_json::from_value(
        serde_json::json!([{ "address": "t7", "status": "idle" }]),
    )
    .unwrap())));
    let mut effect = None;
    for c in format!("@t7\n{text}\n").chars() {
        let code = if c == '\n' {
            KeyCode::Enter
        } else {
            KeyCode::Char(c)
        };
        effect = app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }
    let Some(Effect::Job(job)) = effect else {
        panic!("enter sends the text");
    };
    (app, job)
}

/// The message's history without delivery attempts, which the server records as it goes,
/// at no new version.
fn changes(message: &Message) -> Vec<&hc_inbox_proto::HistoryEntry> {
    message
        .history
        .iter()
        .filter(|entry| !matches!(entry.event, hc_inbox_proto::HistoryEvent::Delivered { .. }))
        .collect()
}

fn token(job: &Job) -> u64 {
    match &job.request {
        Request::Send { token, .. } => *token,
        other => panic!("expected a send, got {other:?}"),
    }
}

/// Tells `app` its send failed after publishing `id`, then takes the job `ctrl-r` makes of it.
fn fail_and_retry(app: &mut App, job: &Job, id: &str) -> Job {
    app.update(Update::Sent {
        token: token(job),
        result: Err(worker::SendFailed {
            error: "the connection dropped".into(),
            published: Some(id.to_string()),
        }),
    });
    assert_eq!(app.unsent.len(), 1);
    match app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)) {
        Some(Effect::Job(retry)) => retry,
        other => panic!("ctrl-r sends it again, got {other:?}"),
    }
}

async fn run(
    jobs: &mpsc::Sender<Job>,
    updates: &Arc<std::sync::Mutex<Receiver<Update>>>,
    job: Job,
) -> Update {
    jobs.send(job).unwrap();
    next(updates).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_after_a_forward_whose_answer_was_lost_sends_nothing_again() {
    let server = TestServer::start().await;
    let (jobs, queued) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
    let updates = shared(receive);

    let (mut app, job) = chat_to_t7("ship it");
    let Update::Sent {
        result: Ok(forwarded),
        ..
    } = run(&jobs, &updates, job.clone()).await
    else {
        panic!("the send goes through");
    };
    let retry = fail_and_retry(&mut app, &job, &forwarded.id);
    let update = run(&jobs, &updates, retry).await;
    let Update::Sent {
        result: Ok(message),
        ..
    } = &update
    else {
        panic!("the retry finds it forwarded: {update:?}");
    };
    assert_eq!(message.version, forwarded.version, "nothing changed");
    let stored = server.client().get(&forwarded.id).await.unwrap();
    assert_eq!(changes(&stored), changes(&forwarded), "no second forward");
    app.update(update);
    assert!(app.unsent.is_empty());
    assert!(!app.notice.as_ref().unwrap().error);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_leaves_a_forward_a_recipient_closed_since_alone() {
    let server = TestServer::start().await;
    let (jobs, queued) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
    let updates = shared(receive);

    let (mut app, job) = chat_to_t7("ship it");
    let Update::Sent {
        result: Ok(forwarded),
        ..
    } = run(&jobs, &updates, job.clone()).await
    else {
        panic!("the send goes through");
    };
    let closed = server
        .client()
        .patch(
            &forwarded.id,
            &hc_inbox_proto::PatchRequest {
                if_version: forwarded.version,
                ops: vec![hc_inbox_proto::Op::SetResolution(Resolution::Dismissed)],
            },
        )
        .await
        .unwrap();

    let retry = fail_and_retry(&mut app, &job, &forwarded.id);
    let update = run(&jobs, &updates, retry).await;
    let Update::Sent {
        result: Ok(message),
        ..
    } = &update
    else {
        panic!("the retry finds the forward in the history: {update:?}");
    };
    assert_eq!(
        message.resolution,
        Some(Resolution::Dismissed),
        "left as closed"
    );
    let stored = server.client().get(&forwarded.id).await.unwrap();
    assert_eq!(stored.version, closed.version, "nothing written");
    assert_eq!(changes(&stored), changes(&closed));
    app.update(update);
    assert!(app.unsent.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_refuses_a_message_forwarded_elsewhere() {
    let server = TestServer::start().await;
    let (jobs, queued) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
    let updates = shared(receive);

    let (mut app, job) = chat_to_t7("ship it");
    let Request::Send { message, .. } = &job.request else {
        unreachable!();
    };
    let published = server.publish((**message).clone()).await;
    let elsewhere = server
        .client()
        .patch(
            &published.id,
            &hc_inbox_proto::PatchRequest {
                if_version: published.version,
                ops: vec![hc_inbox_proto::Op::Forward {
                    to: vec![Address::new(AddressKind::Hc, "t8")],
                    note: None,
                }],
            },
        )
        .await
        .unwrap();

    let retry = fail_and_retry(&mut app, &job, &published.id);
    let update = run(&jobs, &updates, retry).await;
    let Update::Sent {
        result: Err(failed),
        ..
    } = &update
    else {
        panic!("a forward to others is not forwarded over: {update:?}");
    };
    assert!(failed.error.contains("hc:t7"), "{}", failed.error);
    let stored = server.client().get(&published.id).await.unwrap();
    assert_eq!(stored.version, elsewhere.version, "nothing written");
    app.update(update);
    assert_eq!(app.unsent.len(), 1, "kept for ctrl-x");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_after_a_publish_forwards_what_was_published() {
    let server = TestServer::start().await;
    let (jobs, queued) = mpsc::channel();
    let (send, receive) = mpsc::channel();
    let endpoint = server.endpoint();
    std::thread::spawn(move || worker::serve_jobs(endpoint, queued, send));
    let updates = shared(receive);

    let (mut app, job) = chat_to_t7("ship it");
    let Request::Send { message, .. } = &job.request else {
        unreachable!();
    };
    let published = server.publish((**message).clone()).await;
    let changed = server
        .client()
        .patch(
            &published.id,
            &hc_inbox_proto::PatchRequest {
                if_version: published.version,
                ops: vec![hc_inbox_proto::Op::AddLabel("seen".into())],
            },
        )
        .await
        .unwrap();
    assert!(changed.version > published.version);

    let retry = fail_and_retry(&mut app, &job, &published.id);
    let Update::Sent {
        result: Ok(message),
        ..
    } = run(&jobs, &updates, retry).await
    else {
        panic!("the retry forwards it at its current version");
    };
    assert_eq!(message.id, published.id);
    assert_eq!(message.resolution, None);
    assert!(message.has_subscriber(&Address::new(AddressKind::Hc, "t7")));
    let all = server
        .client()
        .list(&hc_inbox_proto::ListQuery::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 1, "nothing is published twice");
}

/// Reviews, against a fake plannotator-tui. The fake is a shell script, so these run on Unix only.
#[cfg(unix)]
mod plannotator {
    use std::os::unix::fs::PermissionsExt;

    use hc_inbox_proto::{HistoryEvent, Op, PatchRequest, Resolution, ReviewRequest};
    use hc_inbox_tui::review::{self, ReviewEvent, Verdict};

    use super::*;

    impl TestServer {
        /// A stand-in for plannotator-tui: `script` runs with the arguments it was given.
        fn fake_plannotator(&self, script: &str) -> PathBuf {
            self.fake_program("plannotator-tui", script)
        }

        fn fake_program(&self, name: &str, script: &str) -> PathBuf {
            let path = self.dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
    }

    fn result_file_writer(record: &str) -> String {
        format!(
            r#"while [ $# -gt 0 ]; do
      if [ "$1" = --result-file ]; then out="$2"; fi
      shift
    done
    printf '%s\n' '{record}' > "$out""#
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_review_reads_its_decision_from_the_result_file() {
        let server = TestServer::start().await;
        let program = server.fake_plannotator(&format!(
            r#"if [ -n "${{HERDR_ENV:-}}" ] || [ -n "${{HC_TERMINAL_ID:-}}" ]; then
      echo "ambient env leaked" >&2
      exit 1
    fi
    {}"#,
            result_file_writer(r#"{"decision":"approved","feedback":"1. typo"}"#)
        ));
        let message = server
            .publish(PublishRequest {
                review: Some(ReviewRequest::File {
                    path: "/plan.md".into(),
                    terminal: None,
                }),
                ..pending("plan")
            })
            .await;
        let review = review::prepare(&message, None).unwrap();
        let endpoint = server.endpoint();
        let event =
            tokio::task::spawn_blocking(move || worker::run_review(&endpoint, &program, review))
                .await
                .unwrap();
        let ReviewEvent::Decided {
            version, decision, ..
        } = event
        else {
            panic!("expected Decided, got {event:?}");
        };
        assert_eq!(version, message.version);
        assert_eq!(decision.decision, Verdict::Approved);
        assert_eq!(decision.feedback.as_deref(), Some("1. typo"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_diff_review_delivers_notes_and_approvals_through_hc_inbox() {
        let server = TestServer::start().await;
        let repo = server.dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();

        let args_file = server.dir.path().join("args");
        let send_only = server.fake_plannotator(&format!(
            r#"printf '%s\n' "$*" > "{0}"
    printf '# Code Review Feedback\n\n1. fix this\n' | sh -c "$PLANNOTATOR_TUI_DELIVER_CMD""#,
            args_file.display()
        ));
        let message = server
            .publish(PublishRequest {
                review: Some(ReviewRequest::Diff {
                    repo: Some(repo.display().to_string()),
                    base: Some("main".into()),
                    commit: None,
                    pr: None,
                    staged: false,
                    unstaged: false,
                    uncommitted: false,
                    terminal: None,
                }),
                ..pending("diff")
            })
            .await;
        let event = run_review(&server, &send_only, None, &message).await;
        let ReviewEvent::Synced {
            label,
            message: after_send,
        } = event
        else {
            panic!("expected Synced, got {event:?}");
        };
        assert_eq!(label, "Changes requested; replied, still pending");
        assert_eq!(after_send.status, Status::Pending);
        assert_eq!(
            std::fs::read_to_string(&args_file).unwrap().trim(),
            format!("review --base main --gate {}", repo.display())
        );

        let approve_with_notes = server.fake_plannotator(
            r##"printf '# Code Review — Approved with Notes\n\nCode review completed — the changes are approved.\n\n1. nit\n' | sh -c "$PLANNOTATOR_TUI_DELIVER_CMD""##,
        );
        let event = run_review(&server, &approve_with_notes, None, &after_send).await;
        let ReviewEvent::Synced {
            label,
            message: after_approve,
        } = event
        else {
            panic!("expected Synced, got {event:?}");
        };
        assert_eq!(label, "Approved with notes; marked done");
        assert_eq!(after_approve.status, Status::Done);
        assert_eq!(after_approve.resolution, Some(Resolution::Answered));

        let stored = server.client().get(&message.id).await.unwrap();
        let replies: Vec<String> = stored
            .history
            .iter()
            .filter_map(|entry| match &entry.event {
                HistoryEvent::Replied { reply } => reply.text.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(replies.len(), 2);
        assert!(replies[0].contains("1. fix this"));
        assert!(replies[1].contains("Approved with Notes"));

        let fake_hc = server.fake_program(
            "fake-hc",
            &format!(
                r#"if [ "$1" = get ]; then printf '{{"foreground":{{"cwd":"{}"}}}}'; else exit 1; fi"#,
                repo.display()
            ),
        );
        let legacy = server
            .publish(PublishRequest {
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
                ..pending("legacy diff")
            })
            .await;
        let bare_approve = server.fake_plannotator(
            r##"printf '# Code Review\n\nCode review completed — no changes requested.\n' | sh -c "$PLANNOTATOR_TUI_DELIVER_CMD""##,
        );
        let event = run_review(&server, &bare_approve, Some(&fake_hc), &legacy).await;
        assert!(matches!(
            event,
            ReviewEvent::Synced { ref label, ref message }
                if label == "Approved; marked done" && message.status == Status::Done
        ));

        let conflicted = server
            .publish(PublishRequest {
                review: Some(ReviewRequest::Diff {
                    repo: Some(repo.display().to_string()),
                    base: None,
                    commit: None,
                    pr: None,
                    staged: false,
                    unstaged: false,
                    uncommitted: true,
                    terminal: None,
                }),
                ..pending("conflict diff")
            })
            .await;
        server
            .client()
            .patch(
                &conflicted.id,
                &PatchRequest {
                    if_version: conflicted.version,
                    ops: vec![Op::SetTitle("updated".into())],
                },
            )
            .await
            .unwrap();
        let conflict_try = server.fake_plannotator(
            r##"sh -c "$PLANNOTATOR_TUI_DELIVER_CMD" <<'EOF' || exit 0
# Code Review

Code review completed — no changes requested.
EOF"##,
        );
        let event = run_review(&server, &conflict_try, None, &conflicted).await;
        assert!(matches!(
            event,
            ReviewEvent::Failed {
                conflict: Some(_),
                ..
            }
        ));

        let failing = server
            .fake_plannotator("echo 'plannotator_tui: No unstaged changes in app' >&2; exit 1");
        assert_eq!(
            run_review(&server, &failing, None, &message).await,
            ReviewEvent::Failed {
                id: message.id.clone(),
                error: "No unstaged changes in app".into(),
                conflict: None,
                saved: None,
            }
        );
    }

    async fn run_review(
        server: &TestServer,
        program: &Path,
        hc: Option<&Path>,
        message: &Message,
    ) -> ReviewEvent {
        let review = review::prepare(message, hc).unwrap();
        let endpoint = server.endpoint();
        let program = program.to_path_buf();
        tokio::task::spawn_blocking(move || worker::run_review(&endpoint, &program, review))
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn r_on_a_body_ends_with_the_message_answered_on_the_server() {
        let server = TestServer::start().await;
        let program = server.fake_plannotator(&result_file_writer(r#"{"decision":"approved"}"#));
        let message = server
            .publish(PublishRequest {
                body: "A plan worth reading.".into(),
                ..pending("plan")
            })
            .await;
        let endpoint = server.endpoint();
        let saved = tokio::task::spawn_blocking(move || {
            let mut app = App::new(false);
            app.update(Update::Connected(vec![message]));
            let Some(Effect::Review(message)) =
                app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE))
            else {
                panic!("r reviews the body");
            };
            let event = worker::run_review(
                &endpoint,
                &program,
                review::prepare(&message, None).unwrap(),
            );
            let Some(Effect::Job(job)) = app.update(Update::Review(event)) else {
                panic!("an approval finishes the message");
            };
            let (jobs, queued) = mpsc::channel();
            let (send, receive) = mpsc::channel();
            jobs.send(job).unwrap();
            drop(jobs);
            worker::serve_jobs(endpoint, queued, send);
            receive.recv().unwrap()
        })
        .await
        .unwrap();
        let Update::Saved { message, .. } = saved else {
            panic!("saved, got {saved:?}");
        };
        assert_eq!(message.status, Status::Done);
        assert_eq!(message.resolution, Some(Resolution::Answered));
    }
}
