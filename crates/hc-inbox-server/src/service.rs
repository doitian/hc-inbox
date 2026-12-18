//! `hc-inbox-server service`: runs the server as a launchd agent on macOS or a systemd user unit
//! on Linux.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use clap::Subcommand;
use hc_inbox_proto::client::blocking::Client;
use hc_inbox_proto::{Endpoint, endpoint};
use hc_inbox_server::Config;
use hc_inbox_server::config::HC_ENV;

#[derive(Subcommand)]
pub enum Action {
    /// Write the service, record where hc and hc-bot are in the config, and start it
    Install,
    /// Stop the service and remove it; the config and the database stay
    Uninstall,
    Start,
    Stop,
    /// Whether the service is installed and the server answers
    Status,
    /// Print the server's log
    Log {
        /// Keep printing what it adds
        #[arg(short, long)]
        follow: bool,
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },
}

/// Variables that decide where the server, hc and hc-bot find their files and sockets. A service
/// starts without the installing shell's environment, so install keeps the ones that are set, and
/// sets `HC_INBOX_SOCKET` to the socket it resolved.
const KEPT_ENV: &[&str] = &[
    "HC_SESSION",
    "HC_SOCKET",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
];

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// What the service runs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Definition {
    exe: PathBuf,
    config: Option<PathBuf>,
    env: Vec<(String, String)>,
}

impl Definition {
    fn args(&self) -> Vec<&Path> {
        let mut args = vec![self.exe.as_path()];
        if let Some(config) = &self.config {
            args.extend([Path::new("--config"), config.as_path()]);
        }
        args
    }
}

pub fn run(action: Action, config: Option<&Path>) -> Result<()> {
    let config_path = match config {
        Some(path) => Some(std::path::absolute(path)?),
        None => None,
    };
    match action {
        Action::Install => install(config_path),
        Action::Uninstall => uninstall(),
        Action::Start => start(config_path.as_deref()),
        Action::Stop => stop(config_path.as_deref()),
        Action::Status => status(config_path.as_deref()),
        Action::Log { follow, lines } => Err(backend::log(follow, lines)),
    }
}

/// The socket of `config` when one is given, else the installed service's, else the default
/// config's.
fn socket(config: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = config {
        return Config::load(path)?.socket_path();
    }
    let installed = std::fs::read_to_string(backend::definition_path()?)
        .ok()
        .and_then(|text| backend::env_value(&text, endpoint::SOCKET_ENV));
    match installed {
        Some(socket) => Ok(PathBuf::from(socket)),
        None => Config::load_default()?.socket_path(),
    }
}

fn install(config_path: Option<PathBuf>) -> Result<()> {
    let file = match &config_path {
        Some(path) => path.clone(),
        None => Config::default_path()?,
    };
    let mut config = if file.exists() {
        Config::load(&file)?
    } else {
        Config::default()
    };
    record_programs(&file, &mut config)?;
    let socket = config.socket_path()?;

    if backend::installed()? {
        backend::stop()?;
    }
    wait_until(STOP_TIMEOUT, || !answers(&socket));
    if answers(&socket) {
        bail!(
            "another server answers on {}; stop it before installing the service",
            socket.display()
        );
    }

    let socket_text = socket
        .to_str()
        .with_context(|| format!("{} is not UTF-8", socket.display()))?;
    let mut env = vec![(endpoint::SOCKET_ENV.to_string(), socket_text.to_string())];
    env.extend(KEPT_ENV.iter().filter_map(|name| {
        let value = std::env::var(name).ok().filter(|value| !value.is_empty())?;
        Some((name.to_string(), value))
    }));
    let definition = Definition {
        exe: std::env::current_exe().context("find this program")?,
        config: config_path,
        env,
    };
    let path = backend::install(&definition)?;
    println!("Installed {}", path.display());
    wait_running(&socket)
}

fn uninstall() -> Result<()> {
    if !backend::installed()? {
        println!("The service is not installed");
        return Ok(());
    }
    let path = backend::uninstall()?;
    println!("Removed {}", path.display());
    Ok(())
}

fn start(config: Option<&Path>) -> Result<()> {
    let socket = socket(config)?;
    if answers(&socket) {
        println!("The server already answers on {}", socket.display());
        return Ok(());
    }
    ensure_installed()?;
    backend::start()?;
    wait_running(&socket)
}

fn stop(config: Option<&Path>) -> Result<()> {
    let socket = socket(config)?;
    ensure_installed()?;
    backend::stop()?;
    if !wait_until(STOP_TIMEOUT, || !answers(&socket)) {
        bail!(
            "a server still answers on {}: one the service didn't start?",
            socket.display()
        );
    }
    println!("Stopped");
    Ok(())
}

fn status(config: Option<&Path>) -> Result<()> {
    let socket = socket(config)?;
    let path = backend::definition_path()?;
    if backend::installed()? {
        println!("service: {} ({})", path.display(), backend::state());
    } else {
        println!("service: not installed");
    }
    println!("socket:  {}", socket.display());
    let health = Client::new(Endpoint::Unix(socket.clone())).and_then(|client| {
        client
            .health()
            .map_err(|err| std::io::Error::other(err.to_string()))
    });
    match health {
        Ok(health) => {
            let counts = health.counts;
            println!(
                "server:  {} answers; {} pending, {} triage, {} new, {} done",
                health.version, counts.pending, counts.triage, counts.new, counts.done
            );
            println!("log:     {}", backend::log_hint()?);
            Ok(())
        }
        Err(err) => {
            println!("log:     {}", backend::log_hint()?);
            bail!("the server does not answer on {}: {err}", socket.display())
        }
    }
}

fn ensure_installed() -> Result<()> {
    if !backend::installed()? {
        bail!("the service is not installed: run hc-inbox-server service install");
    }
    Ok(())
}

fn answers(socket: &Path) -> bool {
    Client::new(Endpoint::Unix(socket.to_path_buf())).is_ok_and(|client| client.health().is_ok())
}

fn wait_running(socket: &Path) -> Result<()> {
    if wait_until(START_TIMEOUT, || answers(socket)) {
        println!("The server answers on {}", socket.display());
        return Ok(());
    }
    bail!(
        "the server did not answer on {} within {}s; see hc-inbox-server service log",
        socket.display(),
        START_TIMEOUT.as_secs()
    )
}

/// Whether `done` held before `timeout`.
fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Sets the config's `hc` and `hc_bot` to where they are now, unless it sets them already: a
/// service's `PATH` has neither.
fn record_programs(file: &Path, config: &mut Config) -> Result<()> {
    let path = std::env::var_os("PATH");
    let mut entries = Vec::new();
    if config.hc.is_none() {
        let hc = std::env::var_os(HC_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .and_then(|hc| find_program(&hc, path.as_ref()))
            .or_else(|| find_program(Path::new("hc"), path.as_ref()));
        match hc {
            Some(hc) => entries.push(("hc", hc)),
            None => eprintln!(
                "warning: hc is not on PATH; deliveries to hc terminals and bots fail until hc is set in {}",
                file.display()
            ),
        }
    }
    if config.hc_bot.is_none() {
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|exe| Some(exe.parent()?.join("hc-bot")))
            .filter(|path| is_executable(path));
        match find_program(Path::new("hc-bot"), path.as_ref()).or(sibling) {
            Some(hc_bot) => entries.push(("hc_bot", hc_bot)),
            None => eprintln!(
                "warning: hc-bot is not on PATH; deliveries to bots fail until hc_bot is set in {}",
                file.display()
            ),
        }
    }
    if entries.is_empty() {
        return Ok(());
    }

    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", file.display())),
    };
    let text = with_programs(&text, &entries)?;
    *config = toml::from_str(&text).with_context(|| format!("parse {}", file.display()))?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    std::fs::write(file, text).with_context(|| format!("write {}", file.display()))?;
    for (key, program) in &entries {
        println!(
            "Recorded {key} = {} in {}",
            program.display(),
            file.display()
        );
    }
    Ok(())
}

/// `text` with `entries` as top-level keys before the rest, which stays as it was.
fn with_programs(text: &str, entries: &[(&str, PathBuf)]) -> Result<String> {
    let mut out = String::from("# Recorded by hc-inbox-server service install\n");
    for (key, program) in entries {
        let program = program
            .to_str()
            .with_context(|| format!("{} is not UTF-8", program.display()))?;
        out.push_str(&format!("{key} = {}\n", toml::Value::from(program)));
    }
    if !text.is_empty() {
        out.push('\n');
        out.push_str(text);
    }
    Ok(out)
}

/// `program` as an absolute path: itself when it has a folder, else the first match on `path`.
fn find_program(program: &Path, path: Option<&OsString>) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return std::path::absolute(program)
            .ok()
            .filter(|program| is_executable(program));
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Runs `command`, failing with its stderr.
fn run_command(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let output = command.output().with_context(|| format!("run {program}"))?;
    if !output.status.success() {
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy())
            .collect();
        bail!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// Replaces this process with `command`; returns only the error if it can't.
fn exec(command: &mut Command) -> anyhow::Error {
    let program = command.get_program().to_string_lossy().into_owned();
    anyhow::Error::new(command.exec()).context(format!("run {program}"))
}

#[cfg(any(target_os = "macos", test))]
mod launchd {
    use super::*;

    pub const LABEL: &str = "com.hc-inbox.server";

    pub fn plist(definition: &Definition, log: &Path) -> Result<String> {
        let mut args = String::new();
        for arg in definition.args() {
            args.push_str(&format!("        <string>{}</string>\n", xml(arg)?));
        }
        let mut env = String::new();
        if !definition.env.is_empty() {
            env.push_str("    <key>EnvironmentVariables</key>\n    <dict>\n");
            for (name, value) in &definition.env {
                env.push_str(&format!(
                    "        <key>{}</key>\n        <string>{}</string>\n",
                    escape(name),
                    escape(value)
                ));
            }
            env.push_str("    </dict>\n");
        }
        let log = xml(log)?;
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
{env}    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>5</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
        ))
    }

    fn xml(path: &Path) -> Result<String> {
        let text = path
            .to_str()
            .with_context(|| format!("{} is not UTF-8", path.display()))?;
        Ok(escape(text))
    }

    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    /// The string after `<key>key</key>` in a plist [`plist`] wrote.
    pub fn value(plist: &str, key: &str) -> Option<String> {
        let (_, rest) = plist.split_once(&format!("<key>{}</key>", escape(key)))?;
        let (value, _) = rest
            .trim_start()
            .strip_prefix("<string>")?
            .split_once("</string>")?;
        Some(
            value
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&"),
        )
    }
}

#[cfg(any(not(target_os = "macos"), test))]
mod systemd {
    use super::*;

    pub fn unit(definition: &Definition) -> Result<String> {
        let exec = definition
            .args()
            .into_iter()
            .map(|arg| {
                let arg = arg
                    .to_str()
                    .with_context(|| format!("{} is not UTF-8", arg.display()))?;
                quote(arg, true)
            })
            .collect::<Result<Vec<_>>>()?
            .join(" ");
        let mut env = String::new();
        for (name, value) in &definition.env {
            env.push_str(&format!(
                "Environment={}\n",
                quote(&format!("{name}={value}"), false)?
            ));
        }
        Ok(format!(
            "[Unit]
Description=hc-inbox server
Documentation=https://github.com/doitian/hc-inbox

[Service]
Type=simple
ExecStart={exec}
{env}Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
"
        ))
    }

    /// The value of `name` in an `Environment=` line of a unit [`unit`] wrote.
    pub fn env(unit: &str, name: &str) -> Option<String> {
        unit.lines().find_map(|line| {
            let assignment = unquote(line.strip_prefix("Environment=")?)?;
            Some(assignment.strip_prefix(name)?.strip_prefix('=')?.to_owned())
        })
    }

    fn unquote(word: &str) -> Option<String> {
        let mut chars = word.strip_prefix('"')?.strip_suffix('"')?.chars();
        let mut out = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next()?),
                '%' => out.push(chars.next().filter(|c| *c == '%')?),
                c => out.push(c),
            }
        }
        Some(out)
    }

    /// A double-quoted word, with `%` escaped from specifier expansion and, in a command line,
    /// `$` from variable expansion.
    fn quote(text: &str, command: bool) -> Result<String> {
        if text.contains(['\n', '\r']) {
            bail!("{text:?} has a line break, which a systemd unit can't hold");
        }
        let mut out = String::from("\"");
        for c in text.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '%' => out.push_str("%%"),
                '$' if command => out.push_str("$$"),
                c => out.push(c),
            }
        }
        out.push('"');
        Ok(out)
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use super::launchd::{LABEL, plist, value};
    use super::*;

    pub fn env_value(definition: &str, name: &str) -> Option<String> {
        value(definition, name)
    }

    /// Where the installed agent writes its log, else where an installed one would.
    fn log_path() -> Result<PathBuf> {
        let installed = std::fs::read_to_string(definition_path()?)
            .ok()
            .and_then(|text| value(&text, "StandardErrorPath"));
        match installed {
            Some(log) => Ok(PathBuf::from(log)),
            None => Ok(endpoint::state_dir()?.join("server.log")),
        }
    }

    pub fn definition_path() -> Result<PathBuf> {
        Ok(endpoint::home()?
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist")))
    }

    pub fn installed() -> Result<bool> {
        Ok(definition_path()?.is_file())
    }

    fn domain() -> String {
        // SAFETY: getuid has no preconditions and cannot fail.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn target() -> String {
        format!("{}/{LABEL}", domain())
    }

    fn launchctl(args: &[&str]) -> Result<()> {
        run_command(Command::new("launchctl").args(args))
    }

    fn loaded() -> bool {
        Command::new("launchctl")
            .args(["print", &target()])
            .output()
            .is_ok_and(|output| output.status.success())
    }

    pub fn install(definition: &Definition) -> Result<PathBuf> {
        let log = endpoint::state_dir()?.join("server.log");
        if let Some(dir) = log.parent() {
            hc_inbox_server::create_private_dir(dir)?;
        }
        let path = definition_path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&path, plist(definition, &log)?)
            .with_context(|| format!("write {}", path.display()))?;
        bootout()?;
        launchctl(&["bootstrap", &domain(), &path.display().to_string()])?;
        Ok(path)
    }

    pub fn uninstall() -> Result<PathBuf> {
        bootout()?;
        let path = definition_path()?;
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        Ok(path)
    }

    pub fn start() -> Result<()> {
        if loaded() {
            launchctl(&["kickstart", &target()])
        } else {
            launchctl(&[
                "bootstrap",
                &domain(),
                &definition_path()?.display().to_string(),
            ])
        }
    }

    /// Unloads the agent, so it stays stopped until `start` or the next login.
    pub fn stop() -> Result<()> {
        bootout()
    }

    /// Unloads the agent if it is loaded. `launchctl bootout` returns before the agent is gone,
    /// and a `bootstrap` meanwhile fails, so this waits for it.
    fn bootout() -> Result<()> {
        if !loaded() {
            return Ok(());
        }
        let result = launchctl(&["bootout", &target()]);
        if wait_until(STOP_TIMEOUT, || !loaded()) {
            return Ok(());
        }
        result?;
        bail!("launchd still has {LABEL} loaded")
    }

    pub fn state() -> &'static str {
        if loaded() { "loaded" } else { "not loaded" }
    }

    pub fn log_hint() -> Result<String> {
        Ok(log_path()?.display().to_string())
    }

    pub fn log(follow: bool, lines: usize) -> anyhow::Error {
        let log = match log_path() {
            Ok(log) => log,
            Err(err) => return err,
        };
        if !log.exists() {
            return anyhow::anyhow!("no log yet at {}", log.display());
        }
        let mut command = Command::new("tail");
        command.arg("-n").arg(lines.to_string());
        if follow {
            command.arg("-F");
        }
        exec(command.arg(&log))
    }
}

#[cfg(not(target_os = "macos"))]
mod backend {
    use super::systemd::{env, unit};
    use super::*;

    pub fn env_value(definition: &str, name: &str) -> Option<String> {
        env(definition, name)
    }

    const UNIT: &str = "hc-inbox-server.service";

    pub fn definition_path() -> Result<PathBuf> {
        let config = endpoint::config_dir()?;
        let base = config.parent().unwrap_or(&config);
        Ok(base.join("systemd/user").join(UNIT))
    }

    pub fn installed() -> Result<bool> {
        Ok(definition_path()?.is_file())
    }

    fn systemctl(args: &[&str]) -> Result<()> {
        run_command(Command::new("systemctl").arg("--user").args(args))
    }

    pub fn install(definition: &Definition) -> Result<PathBuf> {
        let path = definition_path()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&path, unit(definition)?)
            .with_context(|| format!("write {}", path.display()))?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", UNIT])?;
        systemctl(&["restart", UNIT])?;
        Ok(path)
    }

    pub fn uninstall() -> Result<PathBuf> {
        systemctl(&["disable", "--now", UNIT])?;
        let path = definition_path()?;
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        systemctl(&["daemon-reload"])?;
        Ok(path)
    }

    pub fn start() -> Result<()> {
        systemctl(&["start", UNIT])
    }

    pub fn stop() -> Result<()> {
        systemctl(&["stop", UNIT])
    }

    pub fn state() -> String {
        Command::new("systemctl")
            .args(["--user", "is-active", UNIT])
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|state| !state.is_empty())
            .unwrap_or_else(|| "unknown".into())
    }

    pub fn log_hint() -> Result<String> {
        Ok(format!("journalctl --user -u {UNIT}"))
    }

    pub fn log(follow: bool, lines: usize) -> anyhow::Error {
        let mut command = Command::new("journalctl");
        command
            .args(["--user", "-u", UNIT, "-o", "cat", "--no-pager", "-n"])
            .arg(lines.to_string());
        if follow {
            command.arg("-f");
        }
        exec(&mut command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn definition() -> Definition {
        Definition {
            exe: "/opt/hc inbox/hc-inbox-server".into(),
            config: Some("/home/me/100% <inbox>/server.toml".into()),
            env: vec![
                (
                    "HC_INBOX_SOCKET".into(),
                    "/run/100% \"<inbox>\"\\s.sock".into(),
                ),
                ("XDG_RUNTIME_DIR".into(), "/run/user/$UID & co".into()),
            ],
        }
    }

    const LOG: &str = "/home/me/.local/state/hc-inbox/server.log";

    #[test]
    fn the_launchd_agent_runs_the_server_with_its_config_environment_and_log() {
        let plist = launchd::plist(&definition(), Path::new(LOG)).unwrap();
        assert!(plist.contains(
            "    <array>\n        <string>/opt/hc inbox/hc-inbox-server</string>\n        \
             <string>--config</string>\n        <string>/home/me/100% &lt;inbox&gt;/server.toml</string>\n    </array>"
        ));
        assert!(plist.contains(
            "<key>XDG_RUNTIME_DIR</key>\n        <string>/run/user/$UID &amp; co</string>"
        ));
        assert!(plist.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(plist.contains(
            "<key>StandardErrorPath</key>\n    <string>/home/me/.local/state/hc-inbox/server.log</string>"
        ));
        assert!(plist.contains("<string>com.hc-inbox.server</string>"));
    }

    #[test]
    fn the_launchd_agent_leaves_out_what_is_unset() {
        let plist = launchd::plist(
            &Definition {
                config: None,
                env: Vec::new(),
                ..definition()
            },
            Path::new(LOG),
        )
        .unwrap();
        assert!(!plist.contains("--config"));
        assert!(!plist.contains("EnvironmentVariables"));
    }

    #[test]
    fn the_installed_socket_and_log_are_read_back_from_the_definition() {
        let plist = launchd::plist(&definition(), Path::new(LOG)).unwrap();
        let unit = systemd::unit(&definition()).unwrap();
        for (name, value) in &definition().env {
            assert_eq!(launchd::value(&plist, name).as_ref(), Some(value));
            assert_eq!(systemd::env(&unit, name).as_ref(), Some(value));
        }
        assert_eq!(
            launchd::value(&plist, "StandardErrorPath").as_deref(),
            Some(LOG)
        );
        assert_eq!(launchd::value(&plist, "XDG_STATE_HOME"), None);
        assert_eq!(systemd::env(&unit, "XDG_STATE_HOME"), None);
        assert_eq!(systemd::env(&unit, "HC_INBOX"), None);
    }

    #[test]
    fn the_systemd_unit_quotes_its_command_and_environment() {
        let unit = systemd::unit(&definition()).unwrap();
        assert!(unit.contains(
            "ExecStart=\"/opt/hc inbox/hc-inbox-server\" \"--config\" \"/home/me/100%% <inbox>/server.toml\"\n"
        ));
        assert!(unit.contains("Environment=\"XDG_RUNTIME_DIR=/run/user/$UID & co\"\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("WantedBy=default.target\n"));

        let mut odd = definition();
        odd.exe = "/opt/a\"b\\c/$x".into();
        assert!(
            systemd::unit(&odd)
                .unwrap()
                .contains("ExecStart=\"/opt/a\\\"b\\\\c/$$x\"")
        );
        odd.exe = "/opt/a\nb".into();
        assert!(systemd::unit(&odd).is_err());
    }

    #[test]
    fn recorded_programs_go_before_every_table_and_keep_the_rest() {
        let text = r#"# my inbox
listen = "127.0.0.1:7317"
token_file = "~/.config/hc-inbox/token"

[[feed]]
name = "github"
url = "https://example.com/subscribe"
transport = "websocket"

[[forward]]
name = "all"
to = "bot:triage"
"#;
        let out = with_programs(
            text,
            &[
                ("hc", "/opt/bin/hc".into()),
                ("hc_bot", "/home/me/.cargo/bin/hc \"bot\"".into()),
            ],
        )
        .unwrap();
        assert!(out.ends_with(text));
        let config: Config = toml::from_str(&out).unwrap();
        assert_eq!(config.hc.as_deref(), Some(Path::new("/opt/bin/hc")));
        assert_eq!(
            config.hc_bot.as_deref(),
            Some(Path::new("/home/me/.cargo/bin/hc \"bot\""))
        );
        assert_eq!(config.feeds.len(), 1);
        assert_eq!(config.forwards.len(), 1);
        assert!(config.listen.is_some());

        let empty: Config =
            toml::from_str(&with_programs("", &[("hc", "/opt/bin/hc".into())]).unwrap()).unwrap();
        assert_eq!(empty.hc.as_deref(), Some(Path::new("/opt/bin/hc")));
    }

    #[test]
    fn record_programs_keeps_what_the_config_sets() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("server.toml");
        let text = "hc = \"/mine/hc\"\nhc_bot = \"/mine/hc-bot\"\n";
        std::fs::write(&file, text).unwrap();
        let mut config = Config::load(&file).unwrap();
        record_programs(&file, &mut config).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn find_program_looks_on_path_for_an_executable_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(first.join("hc")).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("hc-bot"), "").unwrap();
        std::fs::write(second.join("hc"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(second.join("hc"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let path = std::env::join_paths([
            "relative",
            first.to_str().unwrap(),
            second.to_str().unwrap(),
        ])
        .unwrap();
        assert_eq!(
            find_program(Path::new("hc"), Some(&path)),
            Some(second.join("hc"))
        );
        assert_eq!(find_program(Path::new("hc-bot"), Some(&path)), None);
        assert_eq!(
            find_program(&second.join("hc"), None),
            Some(second.join("hc"))
        );
        assert_eq!(find_program(Path::new("hc"), None), None);
    }
}
