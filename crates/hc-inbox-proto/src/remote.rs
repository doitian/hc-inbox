//! The API of another machine's server, reached with `hc exec --on MACHINE hc-inbox-cli api …`.
//!
//! `hc exec` runs one program to its end and hands back what it wrote, so each call is one run:
//! `api call METHOD PATH` makes the request there (its body, with `--input`, read from stdin)
//! and prints an [`Envelope`] with the server's status and body, whatever the status, so a
//! conflict keeps its `current` message. Events can't stream through it, so `api events`
//! waits up to [`POLL_WAIT`] for events after a sequence number and prints the ones that came.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api::Event;
use crate::client::{Error, Method, Result, blocking};

/// The program run on the other machine.
pub const PROGRAM: &str = "hc-inbox-cli";
/// How long `api events` waits for the first event.
pub const POLL_WAIT: Duration = Duration::from_secs(25);
/// How long `hc exec` lets one call run; a poll's wait fits in it.
const TIMEOUT_SECS: u64 = 60;
/// After the first event, how long `api events` waits for the next before answering.
const BATCH_GAP: Duration = Duration::from_millis(50);
const BATCH_MAX: usize = 1000;

/// What `api call` and `api events` print: the server's status and body, as it wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub status: u16,
    pub body: String,
}

impl Envelope {
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub(crate) async fn call(
    hc: &Path,
    machine: &str,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Envelope> {
    let mut args = vec!["api".to_string(), "call".into()];
    if body.is_some() {
        args.push("--input".into());
    }
    args.extend([method.to_string(), path.to_string()]);
    envelope(machine, exec(hc, machine, args, body).await?)
}

pub(crate) async fn poll_events(hc: &Path, machine: &str, after: u64) -> Result<Vec<Event>> {
    let args = vec![
        "api".to_string(),
        "events".into(),
        "--after".into(),
        after.to_string(),
        "--wait".into(),
        POLL_WAIT.as_secs().to_string(),
    ];
    let envelope = envelope(machine, exec(hc, machine, args, None).await?)?;
    if !envelope.is_success() {
        return Err(crate::client::error_from(
            envelope.status,
            envelope.body.as_bytes(),
        ));
    }
    Ok(serde_json::from_str(&envelope.body)?)
}

fn envelope(machine: &str, stdout: Vec<u8>) -> Result<Envelope> {
    serde_json::from_slice(&stdout).map_err(|err| Error::Remote {
        machine: machine.to_string(),
        error: format!(
            "{PROGRAM} api answered {:?}: {err}",
            String::from_utf8_lossy(&stdout).trim()
        ),
    })
}

async fn exec(
    hc: &Path,
    machine: &str,
    args: Vec<String>,
    input: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    let hc = hc.to_path_buf();
    let name = machine.to_string();
    tokio::task::spawn_blocking(move || exec_blocking(&hc, &name, &args, input))
        .await
        .map_err(|err| Error::Remote {
            machine: machine.to_string(),
            error: err.to_string(),
        })?
}

fn exec_blocking(
    hc: &PathBuf,
    machine: &str,
    args: &[String],
    input: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    let failed = |error: String| Error::Remote {
        machine: machine.to_string(),
        error,
    };
    let mut command = Command::new(hc);
    command
        .args(["exec", "--on", machine, "--timeout"])
        .arg(TIMEOUT_SECS.to_string());
    if input.is_some() {
        command.arg("-i");
    }
    command
        .arg("--")
        .arg(PROGRAM)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|err| failed(format!("cannot run {}: {err}", hc.display())))?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(&input)
            .map_err(|err| failed(format!("cannot write to hc exec: {err}")))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| failed(format!("hc exec: {err}")))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = hc_error(&String::from_utf8_lossy(&output.stderr));
    let mut error = if stderr.is_empty() {
        format!("hc exec ended with {}", output.status)
    } else {
        stderr
    };
    if error.contains("unrecognized subcommand") {
        error.push_str(&format!(
            " (is {PROGRAM} there older than this one? It needs `{PROGRAM} api`)"
        ));
    }
    Err(failed(error))
}

/// What hc wrote to stderr: its own errors are JSON (`{"error":{"message","hint"}}`), shown
/// as their message and hint; anything else, such as the program's own stderr, as written.
pub fn hc_error(stderr: &str) -> String {
    #[derive(Deserialize)]
    struct Wrapped {
        error: HcError,
    }
    #[derive(Deserialize)]
    struct HcError {
        message: String,
        #[serde(default)]
        hint: String,
    }
    let stderr = stderr.trim();
    match serde_json::from_str::<Wrapped>(stderr) {
        Ok(Wrapped { error }) if error.hint.is_empty() => error.message,
        Ok(Wrapped { error }) => format!("{} ({})", error.message, error.hint),
        Err(_) => stderr.to_string(),
    }
}

/// `api call`: one request to this machine's server, answered as an [`Envelope`].
pub fn serve_call(
    client: &blocking::Client,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Envelope> {
    let method = Method::from_bytes(method.as_bytes()).map_err(|_| Error::Remote {
        machine: "this machine".into(),
        error: format!("{method:?} is not an HTTP method"),
    })?;
    let (status, bytes) = client.raw(method, path, body)?;
    Ok(Envelope {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// `api events`: the events after `after`, as a JSON array in an [`Envelope`]: those that come
/// within `wait` of the call, ending a short gap after the first.
pub fn serve_events(client: &blocking::Client, after: u64, wait: Duration) -> Result<Envelope> {
    let mut events = match client.events(Some(after)) {
        Ok(events) => events,
        Err(Error::Api { status, error, .. }) => {
            return Ok(Envelope {
                status,
                body: serde_json::json!({ "error": error }).to_string(),
            });
        }
        Err(err) => return Err(err),
    };
    let (sender, received) = mpsc::channel();
    std::thread::spawn(move || {
        while let Some(event) = events.next_raw() {
            if sender.send(event).is_err() {
                return;
            }
        }
    });
    let mut batch: Vec<String> = Vec::new();
    let mut timeout = wait;
    while batch.len() < BATCH_MAX {
        match received.recv_timeout(timeout) {
            Ok(event) => batch.push(event?),
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) if batch.is_empty() => {
                return Err(Error::Remote {
                    machine: "this machine".into(),
                    error: "the server closed the event stream".into(),
                });
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        timeout = BATCH_GAP;
    }
    Ok(Envelope {
        status: 200,
        body: format!("[{}]", batch.join(",")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hc_errors_show_their_message() {
        assert_eq!(
            hc_error(
                r#"{"error":{"hint":"machines: d7l","kind":"machine_unknown","message":"unknown machine \"nope\""}}"#
            ),
            "unknown machine \"nope\" (machines: d7l)"
        );
        assert_eq!(hc_error(" plain\n"), "plain");
    }

    #[test]
    fn an_unreadable_answer_names_the_machine() {
        let err = envelope("d7l", b"nope".to_vec()).unwrap_err();
        assert!(err.to_string().contains("on d7l"), "{err}");
        let ok = envelope("d7l", br#"{"status":409,"body":"{}"}"#.to_vec()).unwrap();
        assert_eq!(ok.status, 409);
    }
}
