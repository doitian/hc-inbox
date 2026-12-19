//! The herdr-core CLI, `hc`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// A path to `hc`, for a caller such as a service whose `PATH` lacks it.
pub const HC_ENV: &str = "HC_INBOX_HC";

pub const LABEL_KEY: &str = "hc-bot";
/// A shell an earlier run of the bot left in the bots space: `stop` and `rm` end it, delivery passes it by.
const STALE_KEY: &str = "hc-bot-stale";

/// Herdr shows a terminal labeled with a space and a tab there, making the space or tab if it has no such id.
const SPACE_KEY: &str = "herdr.space";
const TAB_KEY: &str = "herdr.tab";
pub const BOTS_SPACE: &str = "hc-bots";

const SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "nu", "dash", "ksh"];

pub struct Hc {
    program: OsString,
}

#[derive(Debug)]
pub struct HcError {
    pub kind: Option<String>,
    pub message: String,
}

impl std::fmt::Display for HcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HcError {}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    #[serde(default)]
    kind: Option<String>,
    message: String,
    #[serde(default)]
    hint: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LsResult {
    terminals: Vec<Listed>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Listed {
    pub address: String,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Terminal {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub created_ms: Option<u64>,
    /// Whether the program ever reported a status; an agent does once it is up.
    #[serde(default)]
    pub reported: Option<bool>,
    #[serde(default)]
    pub status: Option<Status>,
    #[serde(default)]
    pub foreground: Option<Foreground>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct Status {
    pub state: String,
    #[serde(default)]
    pub msg: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Foreground {
    pub name: String,
    pub pid: u32,
    #[serde(default)]
    pub argv: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Screen {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
pub struct Started {
    pub address: String,
}

pub struct Launch<'a> {
    pub bot: &'a str,
    pub cwd: &'a Path,
    pub argv: Vec<String>,
    /// The Herdr tab to show it in. A new one for each start, so a bot never shares a tab with the shell an earlier
    /// run of it left behind.
    pub tab: String,
}

/// A tab id for a run of `bot` that starts at `now_ms`.
pub fn tab_id(bot: &str, now_ms: u64) -> String {
    format!("hc-bot-{bot}-{now_ms}")
}

impl Terminal {
    /// What the program says it is waiting for, if it is blocked on a person.
    pub fn blocked(&self) -> Option<&str> {
        let status = self
            .status
            .as_ref()
            .filter(|status| status.state == "blocked")?;
        Some(status.msg.as_deref().unwrap_or("it needs a person"))
    }

    /// Seconds left of `boot_secs` after the start of a program that hasn't reported a status yet: an agent that is
    /// still starting can drop what is typed into it.
    pub fn booting(&self, boot_secs: u64, now_ms: u64) -> Option<u64> {
        if self.reported != Some(false) {
            return None;
        }
        let age_secs = now_ms.saturating_sub(self.created_ms?) / 1000;
        boot_secs.checked_sub(age_secs).filter(|left| *left > 0)
    }

    pub fn in_herdr(&self) -> bool {
        self.labels.contains_key(SPACE_KEY)
    }

    pub fn in_bots_space(&self) -> bool {
        self.labels.get(SPACE_KEY).map(String::as_str) == Some(BOTS_SPACE)
    }

    pub fn finished(&self) -> bool {
        self.state.as_deref() == Some("finished")
    }

    /// The program exited with an error and the terminal finished.
    pub fn failed(&self) -> bool {
        self.finished() && self.exit_code.is_some_and(|code| code != 0)
    }

    /// Only a shell is left: the bot's program ended and the terminal was revived as a shell.
    pub fn is_bare_shell(&self) -> bool {
        let (Some(foreground), None) = (&self.foreground, &self.status) else {
            return false;
        };
        // A shell running a script or a command has it among its arguments.
        let interactive = foreground
            .argv
            .iter()
            .skip(1)
            .all(|arg| arg.starts_with('-') && arg != "-c");
        Some(foreground.pid) == self.pid
            && interactive
            && SHELLS.contains(&foreground.name.trim_start_matches('-'))
    }
}

impl Hc {
    pub fn from_env() -> Self {
        let program = std::env::var_os(HC_ENV)
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| "hc".into());
        Hc { program }
    }

    /// Live terminals on this machine that carry the bot's label.
    pub fn find(&self, bot: &str) -> Result<Vec<Listed>> {
        self.find_labeled(LABEL_KEY, bot)
    }

    /// Live terminals on this machine that a run of the bot left with only a shell in the bots space.
    pub fn find_stale(&self, bot: &str) -> Result<Vec<Listed>> {
        self.find_labeled(STALE_KEY, bot)
    }

    fn find_labeled(&self, key: &str, bot: &str) -> Result<Vec<Listed>> {
        let label = format!("{key}={bot}");
        let result: LsResult = self.json(&["ls", "--json", "--label", &label])?;
        Ok(result
            .terminals
            .into_iter()
            .filter(|terminal| !terminal.address.contains('/'))
            .collect())
    }

    pub fn get(&self, address: &str) -> Result<Terminal> {
        self.json(&["get", "--json", address])
    }

    /// The terminal's screen and up to `lines` lines of history above it.
    pub fn read(&self, address: &str, lines: u32) -> Result<String> {
        let screen: Screen =
            self.json(&["read", "--json", "--lines", &lines.to_string(), address])?;
        Ok(screen.text)
    }

    pub fn unlabel(&self, address: &str) -> Result<()> {
        self.run(&["label", address, &format!("{LABEL_KEY}=")])
            .map(drop)
    }

    /// Takes the terminal out of delivery but leaves it for `stop` and `rm` to find.
    pub fn mark_stale(&self, address: &str, bot: &str) -> Result<()> {
        self.run(&[
            "label",
            address,
            &format!("{LABEL_KEY}="),
            &format!("{STALE_KEY}={bot}"),
        ])
        .map(drop)
    }

    /// Shows a running terminal in Herdr's bots space.
    pub fn show(&self, address: &str, tab: &str) -> Result<()> {
        self.run(&[
            "label",
            address,
            &format!("{SPACE_KEY}={BOTS_SPACE}"),
            &format!("{TAB_KEY}={tab}"),
        ])
        .map(drop)
    }

    pub fn start(&self, launch: &Launch) -> Result<Started> {
        let name = format!("hc-bot-{}", launch.bot);
        match self.start_named(launch, Some(&name)) {
            Err(err) if is_kind(&err, "name_taken") => self.start_named(launch, None),
            result => result,
        }
    }

    fn start_named(&self, launch: &Launch, name: Option<&str>) -> Result<Started> {
        let label = format!("{LABEL_KEY}={}", launch.bot);
        let space = format!("{SPACE_KEY}={BOTS_SPACE}");
        let tab = format!("{TAB_KEY}={}", launch.tab);
        let cwd = launch
            .cwd
            .to_str()
            .context("the bot's folder is not UTF-8")?;
        let mut args = vec!["run", "--bg", "--json", "--outlive-parent"];
        if let Some(name) = name {
            args.extend(["--name", name]);
        }
        args.extend(["--label", &label, "--label", &space, "--label", &tab]);
        args.extend(["--cwd", cwd, "--"]);
        args.extend(launch.argv.iter().map(String::as_str));
        self.json(&args)
    }

    pub fn send(&self, address: &str, text: &str) -> Result<()> {
        self.run(&["send", "--json", "--", address, text]).map(drop)
    }

    /// Until the program stops working or `seconds` pass. Best effort: the caller sends either way.
    pub fn wait(&self, address: &str, seconds: u64) {
        let _ = self.run(&["wait", "--json", "--timeout", &seconds.to_string(), address]);
    }

    pub fn kill(&self, address: &str) -> Result<()> {
        self.run(&["kill", "--json", address]).map(drop)
    }

    fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T> {
        let stdout = self.run(args)?;
        serde_json::from_str(&stdout)
            .with_context(|| format!("hc {}: unexpected output: {}", args[0], stdout.trim()))
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|err| {
                anyhow!(
                    "cannot run {}: {err}; install herdr-core or set {HC_ENV} to its path",
                    Path::new(&self.program).display()
                )
            })?;
        if output.status.success() {
            return String::from_utf8(output.stdout).context("hc printed invalid UTF-8");
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error = match serde_json::from_str::<ErrorBody>(stderr.trim()) {
            Ok(ErrorBody { error }) => HcError {
                kind: error.kind,
                message: match error.hint {
                    Some(hint) => format!("hc {}: {} ({hint})", args[0], error.message),
                    None => format!("hc {}: {}", args[0], error.message),
                },
            },
            Err(_) if stderr.trim().is_empty() => HcError {
                kind: None,
                message: format!("hc {} failed: {}", args[0], output.status),
            },
            Err(_) => HcError {
                kind: None,
                message: format!("hc {}: {}", args[0], stderr.trim()),
            },
        };
        bail!(error)
    }
}

fn is_kind(err: &anyhow::Error, kind: &str) -> bool {
    err.downcast_ref::<HcError>()
        .is_some_and(|err| err.kind.as_deref() == Some(kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(json: &str) -> Terminal {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn only_a_young_silent_program_is_booting() {
        let silent = terminal(r#"{"created_ms":100000,"reported":false}"#);
        assert_eq!(silent.booting(60, 110_500), Some(50));
        assert_eq!(silent.booting(60, 160_000), None);
        let reported = terminal(r#"{"created_ms":100000,"reported":true}"#);
        assert_eq!(reported.booting(60, 101_000), None);
        assert_eq!(terminal("{}").booting(60, 101_000), None);
    }

    #[test]
    fn only_an_error_exit_has_failed() {
        assert!(terminal(r#"{"state":"finished","exit_code":1}"#).failed());
        assert!(!terminal(r#"{"state":"finished","exit_code":0}"#).failed());
        assert!(!terminal(r#"{"state":"finished","exit_code":null}"#).failed());
        assert!(!terminal(r#"{"state":"live","pid":7,"status":{"state":"idle"}}"#).failed());
        assert!(!terminal("{}").failed());
    }

    #[test]
    fn a_login_shell_alone_is_bare() {
        let t = terminal(
            r#"{"pid":7,"status":null,"foreground":{"name":"-zsh","pid":7,"argv":["-zsh"]}}"#,
        );
        assert!(t.is_bare_shell());
    }

    #[test]
    fn an_agent_is_not_a_bare_shell() {
        let agent = terminal(
            r#"{"pid":7,"status":{"state":"idle"},"foreground":{"name":"claude","pid":7,"argv":["claude"]}}"#,
        );
        assert!(!agent.is_bare_shell());
        let script = terminal(
            r#"{"pid":7,"foreground":{"name":"sh","pid":7,"argv":["sh","-c","run-bot"]}}"#,
        );
        assert!(!script.is_bare_shell());
        let child = terminal(r#"{"pid":7,"foreground":{"name":"vim","pid":9,"argv":["vim"]}}"#);
        assert!(!child.is_bare_shell());
    }
}
