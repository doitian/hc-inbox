//! The Herdr window's CLI, `herdr-app`. hc labels give the bots space and a bot's tab only ids; their names are set
//! here.

use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

use crate::hc::{BOTS_SPACE, HC_ENV};

/// A path to `herdr-app`, for a caller such as a service whose `PATH` lacks it.
pub const HERDR_APP_ENV: &str = "HC_INBOX_HERDR_APP";

/// Herdr makes a space or tab a moment after it takes in a terminal labeled for it.
const RETRY_DELAY: Duration = Duration::from_millis(200);
/// For all of the naming. hc-bot holds the bot's lock meanwhile, and a delivery that outlasts the server's timeout
/// is sent again.
const DEADLINE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(20);

pub struct HerdrApp {
    program: OsString,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
}

enum Outcome {
    Done,
    /// No window or no `herdr-app`: nothing shows the bots, so there is nothing to name.
    NoWindow,
    Missing,
    Failed(String),
}

impl HerdrApp {
    /// `$HC_INBOX_HERDR_APP`, else a `herdr-app` next to `$HC_INBOX_HC`, else `herdr-app` on `PATH`.
    pub fn from_env() -> Self {
        let program = std::env::var_os(HERDR_APP_ENV)
            .filter(|path| !path.is_empty())
            .or_else(|| beside_hc(std::env::var_os(HC_ENV)?))
            .unwrap_or_else(|| "herdr-app".into());
        HerdrApp { program }
    }

    /// Calls the bots space `hc-bots` and the tab `name`. Best effort: it warns, never fails, so a delivery doesn't
    /// depend on the window.
    pub fn name_tab(&self, tab: &str, name: &str) {
        let deadline = Instant::now() + DEADLINE;
        for (command, id, name) in [
            ("space.rename", BOTS_SPACE, BOTS_SPACE),
            ("tab.rename", tab, name),
        ] {
            match self.rename(command, id, name, deadline) {
                Outcome::Done => {}
                Outcome::NoWindow | Outcome::Missing => return,
                Outcome::Failed(err) => {
                    eprintln!("hc-bot: warning: cannot name {id} {name:?} in Herdr: {err}");
                    return;
                }
            }
        }
    }

    fn rename(&self, command: &str, id: &str, name: &str, deadline: Instant) -> Outcome {
        // One JSON object: herdr-app reads a `--name` that looks like JSON, such as 123, as that value.
        let args = json!({ "id": id, "name": name }).to_string();
        loop {
            let (success, stdout, stderr) = match self.run(&["do", command, &args], deadline) {
                Ok(output) => output,
                Err(outcome) => return outcome,
            };
            if success {
                return Outcome::Done;
            }
            let Ok(ErrorBody { error }) = serde_json::from_str(stdout.trim()) else {
                if stderr.contains("no Herdr window") {
                    return Outcome::NoWindow;
                }
                let text = if stderr.trim().is_empty() {
                    stdout
                } else {
                    stderr
                };
                return Outcome::Failed(format!("herdr-app {command}: {}", text.trim()));
            };
            let not_there_yet = error.starts_with("no space ") || error.starts_with("no tab ");
            if !not_there_yet || Instant::now() + RETRY_DELAY >= deadline {
                return Outcome::Failed(format!("herdr-app {command}: {error}"));
            }
            thread::sleep(RETRY_DELAY);
        }
    }

    /// Whether it succeeded, and its stdout and stderr. One still running at `deadline` is killed.
    fn run(&self, args: &[&str], deadline: Instant) -> Result<(bool, String, String), Outcome> {
        let mut child = match Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err(Outcome::Missing),
            Err(err) => {
                return Err(Outcome::Failed(format!(
                    "cannot run {}: {err}",
                    Path::new(&self.program).display()
                )));
            }
        };
        // On threads, so a process that herdr-app leaves holding a pipe can't keep naming past the deadline.
        let stdout = read_on_thread(child.stdout.take());
        let stderr = read_on_thread(child.stderr.take());
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Outcome::Failed(format!(
                        "herdr-app {} gave no answer in {}s",
                        args[1],
                        DEADLINE.as_secs()
                    )));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Outcome::Failed(format!("herdr-app {}: {err}", args[1])));
                }
            }
        };
        if status.success() {
            return Ok((true, String::new(), String::new()));
        }
        let collect = |output: Receiver<Vec<u8>>| {
            let left = deadline.saturating_duration_since(Instant::now());
            String::from_utf8_lossy(&output.recv_timeout(left).unwrap_or_default()).into_owned()
        };
        Ok((false, collect(stdout), collect(stderr)))
    }
}

/// Everything `pipe` gives until it ends, sent once it does.
fn read_on_thread(pipe: Option<impl Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (send, receive) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = send.send(bytes);
        });
    }
    receive
}

fn beside_hc(hc: OsString) -> Option<OsString> {
    let path = Path::new(&hc).parent()?.join("herdr-app");
    path.is_file().then(|| path.into_os_string())
}
