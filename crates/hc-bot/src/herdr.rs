//! The Herdr window's CLI, `herdr-app`. hc labels give the bots space and a bot's tab only ids; their names are set
//! here.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde::Deserialize;

use crate::hc::{BOTS_SPACE, HC_ENV};

/// A path to `herdr-app`, for a caller such as a service whose `PATH` lacks it.
pub const HERDR_APP_ENV: &str = "HC_INBOX_HERDR_APP";

/// Herdr makes a space or tab a moment after it takes in a terminal labeled for it.
const TRIES: u32 = 10;
const RETRY_DELAY: Duration = Duration::from_millis(200);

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
        for (command, id, name) in [
            ("space.rename", BOTS_SPACE, BOTS_SPACE),
            ("tab.rename", tab, name),
        ] {
            match self.rename(command, id, name) {
                Outcome::Done => {}
                Outcome::NoWindow | Outcome::Missing => return,
                Outcome::Failed(err) => {
                    eprintln!("hc-bot: warning: cannot name {id} {name:?} in Herdr: {err}");
                    return;
                }
            }
        }
    }

    fn rename(&self, command: &str, id: &str, name: &str) -> Outcome {
        let mut tries = 0;
        loop {
            tries += 1;
            let output = match Command::new(&self.program)
                .args(["do", command, "--id", id, "--name", name])
                .stdin(Stdio::null())
                .output()
            {
                Ok(output) => output,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Outcome::Missing,
                Err(err) => {
                    return Outcome::Failed(format!(
                        "cannot run {}: {err}",
                        Path::new(&self.program).display()
                    ));
                }
            };
            if output.status.success() {
                return Outcome::Done;
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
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
            if !not_there_yet || tries >= TRIES {
                return Outcome::Failed(format!("herdr-app {command}: {error}"));
            }
            thread::sleep(RETRY_DELAY);
        }
    }
}

fn beside_hc(hc: OsString) -> Option<OsString> {
    let path = Path::new(&hc).parent()?.join("herdr-app");
    path.is_file().then(|| path.into_os_string())
}
