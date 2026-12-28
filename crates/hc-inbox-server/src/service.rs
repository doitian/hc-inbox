//! `hc-inbox-server service`: runs the server as a launchd agent on macOS, a systemd user unit
//! on Linux or a Task Scheduler task on Windows.

use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use clap::Subcommand;
use hc_inbox_proto::api::Health;
use hc_inbox_proto::client::Client;
use hc_inbox_proto::{Endpoint, endpoint};
use hc_inbox_server::Config;
use hc_inbox_server::config::{GOPASS_ENV, HC_ENV, HERDR_APP_ENV};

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
/// sets `HC_INBOX_SOCKET` to the socket the server uses when the config sets none.
const KEPT_ENV: &[&str] = &[
    "HC_SESSION",
    "HC_SOCKET",
    "HERDR_APP_HOME",
    HERDR_APP_ENV,
    GOPASS_ENV,
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
];

/// Variables that hold paths. The service runs in the home folder, so `service` makes them absolute
/// before it resolves anything from them.
const PATH_ENV: &[&str] = &[
    "HOME",
    "HC_INBOX_SOCKET",
    "HC_SOCKET",
    "HERDR_APP_HOME",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
];

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one health request may take, from connecting to its last byte.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the service runs. It runs in the home folder.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Definition {
    exe: PathBuf,
    config: PathBuf,
    env: Vec<(String, String)>,
}

impl Definition {
    fn args(&self) -> [&Path; 3] {
        [&self.exe, Path::new("--config"), &self.config]
    }

    /// The definition whose [`Definition::args`] and `env` a backend read back.
    fn from_parts(args: Vec<String>, env: Vec<(String, String)>) -> Option<Self> {
        let [exe, flag, config] = <[String; 3]>::try_from(args).ok()?;
        (flag == "--config").then(|| Self {
            exe: exe.into(),
            config: config.into(),
            env,
        })
    }

    /// Where the server listens when it starts, reading its config now.
    fn socket(&self) -> Result<PathBuf> {
        socket_of(&Config::load(&self.config)?, &self.env)
    }
}

/// Where a server with `config` and the service variables `env` listens: the config's `socket`,
/// else `HC_INBOX_SOCKET`, resolved in the home folder the service runs in.
fn socket_of(config: &Config, env: &[(String, String)]) -> Result<PathBuf> {
    let socket = match config.configured_socket()? {
        Some(socket) => socket,
        None => match env.iter().find(|(name, _)| name == endpoint::SOCKET_ENV) {
            Some((_, socket)) => PathBuf::from(socket),
            None => endpoint::socket_path()?,
        },
    };
    Ok(endpoint::home()?.join(socket))
}

/// Runs `action`. Call it before this process starts any thread.
pub fn run(action: Action, config: Option<&Path>) -> Result<()> {
    let relative: Vec<(&str, String)> = PATH_ENV
        .iter()
        .filter_map(|name| Some((*name, std::env::var(name).ok()?)))
        .filter(|(_, value)| !value.is_empty() && Path::new(value).is_relative())
        .collect();
    if !relative.is_empty() {
        let cwd = current_dir()?;
        for (name, value) in relative {
            // SAFETY: no other thread runs yet, as the caller ensures.
            unsafe { std::env::set_var(name, absolute_in(&cwd, Path::new(&value))) };
        }
    }
    let config_path = match config {
        Some(path) if path.is_relative() => Some(absolute_in(&current_dir()?, path)),
        path => path.map(Path::to_path_buf),
    };
    match action {
        Action::Install => install(Plan::new(
            config_path,
            Config::default_path()?,
            &current_dir()?,
        )?),
        Action::Uninstall => uninstall(),
        Action::Start => start(config_path.as_deref()),
        Action::Stop => stop(config_path.as_deref()),
        Action::Status => status(config_path.as_deref()),
        #[cfg(unix)]
        Action::Log { follow, lines } => Err(backend::log(follow, lines)),
        #[cfg(windows)]
        Action::Log { follow, lines } => backend::log(follow, lines),
    }
}

fn current_dir() -> Result<PathBuf> {
    std::env::current_dir().context("find the current folder")
}

/// `path` resolved in `cwd`, without `.` parts.
fn absolute_in(cwd: &Path, path: &Path) -> PathBuf {
    cwd.join(path).components().collect()
}

fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .with_context(|| format!("{} is not UTF-8", path.display()))
}

/// Whether this tool's service file is there, whether or not [`installed`] can read it.
fn has_service() -> Result<bool> {
    Ok(read_service(&backend::definition_path()?, backend::is_ours)?.is_some())
}

/// The installed service, or `None` when there is none.
fn installed() -> Result<Option<Definition>> {
    let path = backend::definition_path()?;
    let Some(text) = read_service(&path, backend::is_ours)? else {
        return Ok(None);
    };
    match backend::parse(&text) {
        Some(definition) => Ok(Some(definition)),
        None => bail!(
            "{} was written by an older hc-inbox-server: uninstall it and install again",
            path.display()
        ),
    }
}

/// The text of the service file at `path`, or `None` when nothing is there. Fails on anything
/// else there, which no command may change: a link, a folder, any other kind of file, or a file
/// that `is_ours` says this tool didn't write.
fn read_service(path: &Path, is_ours: impl Fn(&str) -> bool) -> Result<Option<String>> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("inspect {}", path.display())),
    };
    let kind = metadata.file_type();
    if !kind.is_file() {
        let kind = if kind.is_symlink() {
            "a link"
        } else if kind.is_dir() {
            "a folder"
        } else {
            "not a regular file"
        };
        bail!(
            "{} is {kind}, not a service file hc-inbox-server wrote; move it away first",
            path.display()
        );
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if !is_ours(&text) {
        bail!(
            "{} is not a service file hc-inbox-server wrote; move it away first",
            path.display()
        );
    }
    Ok(Some(text))
}

/// Writes `text` to a new file and renames it to `path`, which replaces whatever is at `path`
/// rather than writing through it.
fn write_service(path: &Path, text: &str) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| format!("{} has no folder", path.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("write in {}", dir.display()))?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .with_context(|| format!("write {}", file.path().display()))?;
    #[cfg(unix)]
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("write {}", file.path().display()))?;
    file.persist(path)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Fails when `config` is not the config `definition` runs with.
fn check_config(definition: &Definition, config: Option<&Path>) -> Result<()> {
    match config {
        Some(config) if !same_file(config, &definition.config) => bail!(
            "the service runs with --config {}, not {}: install it again to change that",
            definition.config.display(),
            config.display()
        ),
        _ => Ok(()),
    }
}

/// The installed service's socket, else the socket of `config` or of the default config.
fn socket(config: Option<&Path>) -> Result<PathBuf> {
    if let Some(definition) = installed()? {
        check_config(&definition, config)?;
        return definition.socket();
    }
    match config {
        Some(path) => Config::load(path)?.socket_path(),
        None => Config::load_default()?.socket_path(),
    }
}

/// What `install` writes, worked out before it changes anything.
struct Plan {
    file: PathBuf,
    config: Config,
    service: String,
    socket: PathBuf,
}

impl Plan {
    /// The service for the config file `config`, else `default`, with relative paths in the
    /// arguments and the environment resolved in `cwd`.
    fn new(config: Option<PathBuf>, default: PathBuf, cwd: &Path) -> Result<Self> {
        let file = absolute_in(cwd, &config.unwrap_or(default));
        let config = if file.exists() {
            Config::load(&file)?
        } else {
            Config::default()
        };
        check_paths(&file, &config)?;

        let mut env = vec![(
            endpoint::SOCKET_ENV.to_string(),
            path_text(&absolute_in(cwd, &endpoint::socket_path()?))?,
        )];
        env.extend(kept_env(
            cwd,
            |name| std::env::var(name).ok(),
            std::env::var_os("PATH").as_ref(),
        )?);
        let definition = Definition {
            exe: std::env::current_exe().context("find this program")?,
            config: file.clone(),
            env,
        };
        let service = backend::render(&definition)?;
        let socket = socket_of(&config, &definition.env)?;
        Ok(Self {
            file,
            config,
            service,
            socket,
        })
    }
}

fn install(plan: Plan) -> Result<()> {
    backend::check_install()?;
    let old_socket = match has_service()? {
        true => Some(installed().ok().flatten().and_then(|old| old.socket().ok())),
        false => None,
    };
    let maybe_ours = backend::running()
        && old_socket
            .as_ref()
            .is_some_and(|old| old.as_ref().is_none_or(|old| *old == plan.socket));
    if !maybe_ours && answers(&plan.socket, PROBE_TIMEOUT) {
        bail!(
            "another server answers on {}; stop it before installing the service",
            plan.socket.display()
        );
    }

    let mut config = plan.config;
    record_programs(&plan.file, &mut config)?;
    if !plan.file.exists() {
        if let Some(dir) = plan.file.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        std::fs::write(&plan.file, "").with_context(|| format!("write {}", plan.file.display()))?;
    }

    if let Some(old_socket) = old_socket {
        backend::stop()?;
        if let Some(old_socket) = old_socket {
            wait_until(STOP_TIMEOUT, |_| !answers(&old_socket, PROBE_TIMEOUT));
        }
        if answers(&plan.socket, PROBE_TIMEOUT) {
            bail!(
                "another server answers on {} after the service stopped; stop it and install again",
                plan.socket.display()
            );
        }
    }

    let path = backend::install(&plan.service)?;
    println!("Installed {}", path.display());
    wait_running(&plan.socket)
}

/// Refuses relative paths in `config`: the service runs in the home folder, so they would point
/// elsewhere than they do here.
fn check_paths(file: &Path, config: &Config) -> Result<()> {
    let mut paths = vec![
        ("socket".to_string(), config.socket.as_deref()),
        ("db".to_string(), config.db.as_deref()),
        ("token_file".to_string(), config.token_file.as_deref()),
        (
            "http_secret_file".to_string(),
            config.http_secret_file.as_deref(),
        ),
    ];
    if let Some(linear) = &config.linear {
        paths.push((
            "token_file of linear".to_string(),
            linear.token_file.as_deref(),
        ));
    }
    for feed in &config.feeds {
        paths.push((
            format!("token_file of feed {}", feed.name),
            feed.token_file.as_deref(),
        ));
    }
    for notify in &config.notifies {
        if let Some(pushover) = &notify.pushover {
            for (key, file) in [
                ("token_file", &pushover.token_file),
                ("user_file", &pushover.user_file),
            ] {
                paths.push((format!("{key} of notify {}", notify.name), file.as_deref()));
            }
        }
    }
    let notify_programs = config.notifies.iter().filter_map(|notify| {
        let program = notify.command.as_ref()?.first()?;
        Some((
            format!("command of notify {}", notify.name),
            Path::new(program),
        ))
    });
    for (key, program) in [
        ("hc".to_string(), config.hc.as_deref()),
        ("hc_bot".to_string(), config.hc_bot.as_deref()),
    ]
    .into_iter()
    .chain(notify_programs.map(|(key, program)| (key, Some(program))))
    {
        let program = program.filter(|program| program.components().count() > 1);
        paths.push((key, program));
    }
    let relative: Vec<String> = paths
        .into_iter()
        .filter_map(|(key, path)| {
            let path = path.filter(|path| path.is_relative() && !path.starts_with("~"))?;
            Some(format!("{key} = {:?}", path.display().to_string()))
        })
        .collect();
    if !relative.is_empty() {
        bail!(
            "{} has relative paths, which the service, running in the home folder, would read \
             elsewhere: {}. Make them absolute or start them with ~/",
            file.display(),
            relative.join(", ")
        );
    }
    Ok(())
}

fn uninstall() -> Result<()> {
    if !has_service()? {
        println!("The service is not installed");
        return Ok(());
    }
    backend::check_owned()?;
    let path = backend::uninstall()?;
    println!("Removed {}", path.display());
    Ok(())
}

fn start(config: Option<&Path>) -> Result<()> {
    let socket = socket(config)?;
    if answers(&socket, PROBE_TIMEOUT) {
        println!("The server already answers on {}", socket.display());
        return Ok(());
    }
    ensure_installed()?;
    backend::check_owned()?;
    backend::start()?;
    wait_running(&socket)
}

/// Stops the service even when its config can't be read, which only skips the check that the
/// server stopped answering.
fn stop(config: Option<&Path>) -> Result<()> {
    ensure_installed()?;
    let socket = stopping_socket(installed(), config)?;
    backend::check_owned()?;
    backend::stop()?;
    match socket {
        Ok(socket) => {
            if !wait_until(STOP_TIMEOUT, |_| !answers(&socket, PROBE_TIMEOUT)) {
                bail!(
                    "a server still answers on {}: one the service didn't start?",
                    socket.display()
                );
            }
        }
        Err(err) => eprintln!(
            "warning: not checking that the server stopped answering, as its socket is unknown: {err:#}"
        ),
    }
    println!("Stopped");
    Ok(())
}

/// The socket to watch while the `installed` service stops, or why it is unknown. Fails only when
/// `config` is not the installed one.
fn stopping_socket(
    installed: Result<Option<Definition>>,
    config: Option<&Path>,
) -> Result<Result<PathBuf>> {
    Ok(match installed {
        Ok(Some(definition)) => {
            check_config(&definition, config)?;
            definition.socket()
        }
        Ok(None) => Err(anyhow::anyhow!("the service file is gone")),
        Err(err) => Err(err),
    })
}

fn status(config: Option<&Path>) -> Result<()> {
    let path = backend::definition_path()?;
    if has_service()? {
        println!("service: {} ({})", path.display(), backend::state());
    } else {
        println!("service: not installed");
    }
    let socket = socket(config)?;
    println!("socket:  {}", socket.display());
    match health(&socket, PROBE_TIMEOUT) {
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
    if !has_service()? {
        bail!("the service is not installed: run hc-inbox-server service install");
    }
    Ok(())
}

/// The server's health, failing when the whole request takes longer than `timeout`.
fn health(socket: &Path, timeout: Duration) -> Result<Health> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let client = Client::new(Endpoint::Local(socket.to_path_buf()));
    match runtime.block_on(async { tokio::time::timeout(timeout, client.health()).await }) {
        Ok(health) => Ok(health?),
        Err(_) => bail!("no answer within {}s", timeout.as_secs_f32()),
    }
}

/// Whether the server answers within `timeout`, at most [`PROBE_TIMEOUT`].
fn answers(socket: &Path, timeout: Duration) -> bool {
    health(socket, timeout.min(PROBE_TIMEOUT)).is_ok()
}

fn wait_running(socket: &Path) -> Result<()> {
    if wait_until(START_TIMEOUT, |left| answers(socket, left)) {
        println!("The server answers on {}", socket.display());
        return Ok(());
    }
    bail!(
        "the server did not answer on {} within {}s; see hc-inbox-server service log",
        socket.display(),
        START_TIMEOUT.as_secs()
    )
}

/// Whether `done` held before `timeout`. `done` gets the time left: a check that takes longer
/// makes the wait overrun by as much.
fn wait_until(timeout: Duration, mut done: impl FnMut(Duration) -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done(deadline.saturating_duration_since(Instant::now())) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(Duration::from_millis(200)));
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
            .and_then(|exe| {
                Some(
                    exe.parent()?
                        .join(format!("hc-bot{}", std::env::consts::EXE_SUFFIX)),
                )
            })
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

/// The `KEPT_ENV` variables that `var` has, with paths made absolute in `cwd`. herdr-app given by name is looked up on
/// `path`, as the service's `PATH` lacks it.
fn kept_env(
    cwd: &Path,
    var: impl Fn(&str) -> Option<String>,
    path: Option<&OsString>,
) -> Result<Vec<(String, String)>> {
    let mut env = Vec::new();
    for name in KEPT_ENV {
        let Some(value) = var(name).filter(|value| !value.is_empty()) else {
            continue;
        };
        let value = match *name {
            "HC_SESSION" => value,
            HERDR_APP_ENV | GOPASS_ENV if Path::new(&value).components().count() == 1 => {
                match find_program(Path::new(&value), path) {
                    Some(program) => path_text(&program)?,
                    None => value,
                }
            }
            _ => path_text(&absolute_in(cwd, Path::new(&value)))?,
        };
        env.push((name.to_string(), value));
    }
    Ok(env)
}

/// `program` as an absolute path: itself when it has a folder, else the first match on `path`.
/// On Windows a name without an extension is looked for as `.exe`, `.com`, `.cmd` and `.bat`,
/// as a program is run there.
fn find_program(program: &Path, path: Option<&OsString>) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return std::path::absolute(program)
            .ok()
            .and_then(|program| with_extensions(&program).find(|path| is_executable(path)));
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| with_extensions(&dir.join(program)).collect::<Vec<_>>())
        .find(|candidate| is_executable(candidate))
}

/// The files that running `program` may start.
fn with_extensions(program: &Path) -> impl Iterator<Item = PathBuf> {
    let extensions: &[&str] = if cfg!(windows) && program.extension().is_none() {
        &["exe", "com", "cmd", "bat"]
    } else {
        &[""]
    };
    extensions.iter().map(move |extension| {
        if extension.is_empty() {
            program.to_path_buf()
        } else {
            program.with_extension(extension)
        }
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// Whether `a` and `b` are the same path, after following links when both exist.
fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (std::fs::canonicalize(a), std::fs::canonicalize(b)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// Runs `command`, failing with its stderr.
#[cfg(unix)]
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
#[cfg(unix)]
fn exec(command: &mut Command) -> anyhow::Error {
    let program = command.get_program().to_string_lossy().into_owned();
    anyhow::Error::new(command.exec()).context(format!("run {program}"))
}

#[cfg(any(target_os = "macos", all(unix, test)))]
mod launchd {
    use super::*;

    pub const LABEL: &str = "com.hc-inbox.server";

    pub fn plist(definition: &Definition, log: &Path, home: &Path) -> Result<String> {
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
        let home = xml(home)?;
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
{env}    <key>WorkingDirectory</key>
    <string>{home}</string>
    <key>RunAtLoad</key>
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

    /// The definition in a plist [`plist`] wrote.
    pub fn definition(plist: &str) -> Option<Definition> {
        let args = elements(section(plist, "ProgramArguments", "</array>")?)
            .into_iter()
            .map(|(_, arg)| arg)
            .collect();
        let env = match section(plist, "EnvironmentVariables", "</dict>") {
            Some(dict) => elements(dict)
                .chunks(2)
                .map(|pair| match pair {
                    [("key", name), ("string", value)] => Some((name.clone(), value.clone())),
                    _ => None,
                })
                .collect::<Option<_>>()?,
            None => Vec::new(),
        };
        Definition::from_parts(args, env)
    }

    /// Whether `plist` is one this tool wrote, in this version or an older one.
    pub fn is_ours(plist: &str) -> bool {
        definition(plist).is_some() || value(plist, "Label").as_deref() == Some(LABEL)
    }

    /// The plist path in what `launchctl print` says about a loaded service.
    pub fn loaded_path(print: &str) -> Option<&str> {
        print
            .lines()
            .find_map(|line| line.trim().strip_prefix("path = "))
    }

    /// The string after `<key>key</key>` in a plist [`plist`] wrote.
    pub fn value(plist: &str, key: &str) -> Option<String> {
        let (_, rest) = plist.split_once(&format!("<key>{}</key>", escape(key)))?;
        let (value, _) = rest
            .trim_start()
            .strip_prefix("<string>")?
            .split_once("</string>")?;
        Some(unescape(value))
    }

    /// What follows `<key>key</key>` up to `end`.
    fn section<'a>(plist: &'a str, key: &str, end: &str) -> Option<&'a str> {
        let (_, rest) = plist.split_once(&format!("<key>{}</key>", escape(key)))?;
        let rest = rest.trim_start();
        Some(rest.split_once(end).map_or(rest, |(section, _)| section))
    }

    /// The `<key>` and `<string>` elements in `xml`, in order and unescaped.
    fn elements(xml: &str) -> Vec<(&str, String)> {
        let mut out = Vec::new();
        let mut rest = xml;
        while let Some((_, tag_and_rest)) = rest.split_once('<') {
            let Some((tag, after)) = tag_and_rest.split_once('>') else {
                break;
            };
            rest = after;
            if tag == "key" || tag == "string" {
                let Some((value, after)) = rest.split_once(&format!("</{tag}>")) else {
                    break;
                };
                out.push((tag, unescape(value)));
                rest = after;
            }
        }
        out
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

    fn unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }
}

#[cfg(any(all(unix, not(target_os = "macos")), all(unix, test)))]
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
{DOCUMENTATION}

[Service]
Type=simple
ExecStart={exec}
{env}WorkingDirectory=~
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
"
        ))
    }

    const DOCUMENTATION: &str = "Documentation=https://github.com/doitian/hc-inbox";

    /// Whether `unit` is one this tool wrote, in this version or an older one.
    pub fn is_ours(unit: &str) -> bool {
        definition(unit).is_some() || unit.lines().any(|line| line == DOCUMENTATION)
    }

    /// The definition in a unit [`unit`] wrote.
    pub fn definition(unit: &str) -> Option<Definition> {
        let args = words(
            unit.lines()
                .find_map(|line| line.strip_prefix("ExecStart="))?,
            true,
        )?;
        let env = unit
            .lines()
            .filter_map(|line| line.strip_prefix("Environment="))
            .map(|line| {
                let [assignment] = <[String; 1]>::try_from(words(line, false)?).ok()?;
                let (name, value) = assignment.split_once('=')?;
                Some((name.to_owned(), value.to_owned()))
            })
            .collect::<Option<_>>()?;
        Definition::from_parts(args, env)
    }

    /// The user unit folder in the manager's `UnitPath`, as `systemctl --user show` prints it:
    /// the first `systemd/user` folder under `home`.
    pub fn unit_dir(unit_path: &str, home: &Path) -> Option<PathBuf> {
        unit_path
            .split_whitespace()
            .map(Path::new)
            .find(|dir| dir.starts_with(home) && dir.ends_with("systemd/user"))
            .map(Path::to_path_buf)
    }

    /// Whether a unit in `dir` takes precedence over the one at `loaded`, by their folders'
    /// order in the manager's `UnitPath`.
    pub fn overrides(unit_path: &str, dir: &Path, loaded: &Path) -> bool {
        let dirs: Vec<&Path> = unit_path.split_whitespace().map(Path::new).collect();
        let position = |dir: &Path| dirs.iter().position(|candidate| *candidate == dir);
        match (position(dir), loaded.parent().and_then(position)) {
            (Some(ours), Some(theirs)) => ours < theirs,
            _ => false,
        }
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

    /// The words [`quote`] wrote, separated by spaces.
    fn words(line: &str, command: bool) -> Option<Vec<String>> {
        let mut chars = line.chars().peekable();
        let mut words = Vec::new();
        loop {
            while chars.next_if_eq(&' ').is_some() {}
            if chars.peek().is_none() {
                return Some(words);
            }
            if chars.next()? != '"' {
                return None;
            }
            let mut word = String::new();
            loop {
                match chars.next()? {
                    '"' => break,
                    '\\' => word.push(chars.next()?),
                    '%' => word.push(chars.next().filter(|c| *c == '%')?),
                    '$' if command => word.push(chars.next().filter(|c| *c == '$')?),
                    c => word.push(c),
                }
            }
            words.push(word);
        }
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use super::launchd::{LABEL, definition, loaded_path, plist, value};
    use super::*;

    pub fn parse(text: &str) -> Option<Definition> {
        definition(text)
    }

    pub fn is_ours(text: &str) -> bool {
        launchd::is_ours(text)
    }

    pub fn render(definition: &Definition) -> Result<String> {
        plist(
            definition,
            &endpoint::state_dir()?.join("server.log"),
            &endpoint::home()?,
        )
    }

    /// Fails when launchd has the label loaded from a plist other than this tool's.
    pub fn check_owned() -> Result<()> {
        let path = definition_path()?;
        let print = Command::new("launchctl")
            .args(["print", &target()])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        match print.as_deref().and_then(loaded_path) {
            Some(loaded) if !same_file(Path::new(loaded), &path) => bail!(
                "launchd has {LABEL} loaded from {loaded}, not {}; unload that one first",
                path.display()
            ),
            _ => Ok(()),
        }
    }

    pub fn check_install() -> Result<()> {
        check_owned()
    }

    pub fn running() -> bool {
        loaded()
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

    pub fn install(service: &str) -> Result<PathBuf> {
        hc_inbox_server::create_private_dir(&endpoint::state_dir()?)?;
        let path = definition_path()?;
        write_service(&path, service)?;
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
        if wait_until(STOP_TIMEOUT, |_| !loaded()) {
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

#[cfg(all(unix, not(target_os = "macos")))]
mod backend {
    use super::systemd::{definition, overrides, unit, unit_dir};
    use super::*;

    const UNIT: &str = "hc-inbox-server.service";

    pub fn parse(text: &str) -> Option<Definition> {
        definition(text)
    }

    pub fn is_ours(text: &str) -> bool {
        systemd::is_ours(text)
    }

    pub fn render(definition: &Definition) -> Result<String> {
        unit(definition)
    }

    /// The unit this tool writes, in the user folder of the manager's search path, which is not
    /// the calling shell's `XDG_CONFIG_HOME`.
    pub fn definition_path() -> Result<PathBuf> {
        let home = endpoint::home()?;
        let dir = show(&["--property=UnitPath", "--value"])
            .and_then(|unit_path| unit_dir(&unit_path, &home))
            .unwrap_or_else(|| home.join(".config/systemd/user"));
        Ok(dir.join(UNIT))
    }

    /// The file the manager loaded the unit from.
    fn fragment() -> Option<PathBuf> {
        show(&["--property=FragmentPath", "--value", UNIT]).map(PathBuf::from)
    }

    /// Fails when the manager runs the unit from a file other than this tool's, which
    /// `systemctl` would act on by name.
    pub fn check_owned() -> Result<()> {
        let path = definition_path()?;
        match fragment() {
            Some(loaded) if !same_file(&loaded, &path) => bail!(
                "systemd loads {UNIT} from {}, not {}, which this tool manages",
                loaded.display(),
                path.display()
            ),
            _ => Ok(()),
        }
    }

    /// Fails when a unit file the manager prefers to this tool's would hide it.
    pub fn check_install() -> Result<()> {
        let path = definition_path()?;
        let Some(loaded) = fragment().filter(|loaded| !same_file(loaded, &path)) else {
            return Ok(());
        };
        let unit_path = show(&["--property=UnitPath", "--value"]).unwrap_or_default();
        match path.parent() {
            Some(dir) if overrides(&unit_path, dir, &loaded) => Ok(()),
            _ => bail!(
                "systemd loads {UNIT} from {}, which takes precedence over {}; remove it first",
                loaded.display(),
                path.display()
            ),
        }
    }

    /// What `systemctl --user show` prints, when it succeeds and prints something.
    fn show(args: &[&str]) -> Option<String> {
        let output = Command::new("systemctl")
            .args(["--user", "show"])
            .args(args)
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let text = String::from_utf8(output.stdout).ok()?;
        Some(text.trim().to_owned()).filter(|text| !text.is_empty())
    }

    fn systemctl(args: &[&str]) -> Result<()> {
        run_command(Command::new("systemctl").arg("--user").args(args))
    }

    pub fn install(service: &str) -> Result<PathBuf> {
        let path = definition_path()?;
        write_service(&path, service)?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", UNIT])?;
        systemctl(&["restart", UNIT])?;
        Ok(path)
    }

    pub fn uninstall() -> Result<PathBuf> {
        let path = definition_path()?;
        systemctl(&["disable", "--now", UNIT])?;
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

    pub fn running() -> bool {
        Command::new("systemctl")
            .args(["--user", "--quiet", "is-active", UNIT])
            .status()
            .is_ok_and(|status| status.success())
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

/// The Task Scheduler task that runs the server on Windows. Task Scheduler can neither hide a
/// console window nor set variables or redirect output for a program it starts, so the task runs
/// the server in a headless console host, and passes the variables and the log file to it as
/// arguments.
#[cfg(any(windows, test))]
mod task {
    use super::*;

    const DESCRIPTION: &str = "hc-inbox server, https://github.com/doitian/hc-inbox";

    /// The task's XML: the server starts at `user`'s logon, in their session, in `home`.
    pub fn xml(
        definition: &Definition,
        log: &Path,
        home: &Path,
        user: &str,
        conhost: &Path,
    ) -> Result<String> {
        let mut args = vec!["--headless".to_string()];
        for arg in definition.args() {
            args.push(path_text(arg)?);
        }
        args.extend(["--log-file".to_string(), path_text(log)?]);
        for (name, value) in &definition.env {
            args.extend(["--env".to_string(), format!("{name}={value}")]);
        }
        let arguments = args
            .iter()
            .map(|arg| quote(arg))
            .collect::<Result<Vec<_>>>()?
            .join(" ");
        let arguments = escape(&arguments);
        let user = escape(user);
        let home = escape(&path_text(home)?);
        let conhost = escape(&path_text(conhost)?);
        Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{DESCRIPTION}</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{conhost}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{home}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
        ))
    }

    /// The definition in a task [`xml`] wrote.
    pub fn definition(xml: &str) -> Option<Definition> {
        let mut args = split(&element(xml, "Arguments")?)?.into_iter();
        if args.next()? != "--headless" {
            return None;
        }
        let exe = args.next()?;
        let mut config = None;
        let mut env = Vec::new();
        while let Some(flag) = args.next() {
            let value = args.next()?;
            match flag.as_str() {
                "--config" if config.is_none() => config = Some(value),
                "--log-file" => {}
                "--env" => {
                    let (name, value) = value.split_once('=')?;
                    env.push((name.to_owned(), value.to_owned()));
                }
                _ => return None,
            }
        }
        Definition::from_parts(vec![exe, "--config".into(), config?], env)
    }

    /// The log file of a task [`xml`] wrote.
    pub fn log(xml: &str) -> Option<PathBuf> {
        let args = split(&element(xml, "Arguments")?)?;
        let at = args.iter().position(|arg| arg == "--log-file")?;
        args.get(at + 1).map(PathBuf::from)
    }

    /// Whether `xml` is a task this tool registered, in this version or an older one.
    pub fn is_ours(xml: &str) -> bool {
        definition(xml).is_some() || element(xml, "Description").as_deref() == Some(DESCRIPTION)
    }

    /// The unescaped text of the first `<tag>` element.
    fn element(xml: &str, tag: &str) -> Option<String> {
        let (_, rest) = xml.split_once(&format!("<{tag}>"))?;
        let (text, _) = rest.split_once(&format!("</{tag}>"))?;
        Some(unescape(text))
    }

    /// `arg` as one argument of a command line, as programs built with the Microsoft C runtime
    /// and Rust's standard library read it.
    pub fn quote(arg: &str) -> Result<String> {
        if arg.contains(['\n', '\r', '\0']) {
            bail!("{arg:?} has a line break, which a task's command line can't hold");
        }
        if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
            return Ok(arg.to_owned());
        }
        let mut out = String::from('"');
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                c => {
                    out.push_str(&"\\".repeat(backslashes));
                    out.push(c);
                    backslashes = 0;
                }
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        Ok(out)
    }

    /// The arguments of a command line, read as [`quote`] writes them.
    pub fn split(line: &str) -> Option<Vec<String>> {
        let mut chars = line.chars().peekable();
        let mut args = Vec::new();
        loop {
            while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
            if chars.peek().is_none() {
                return Some(args);
            }
            let mut arg = String::new();
            let mut quoted = false;
            while let Some(c) = chars.next_if(|c| quoted || (*c != ' ' && *c != '\t')) {
                match c {
                    '\\' => {
                        let mut count = 1;
                        while chars.next_if_eq(&'\\').is_some() {
                            count += 1;
                        }
                        if chars.peek() == Some(&'"') {
                            arg.push_str(&"\\".repeat(count / 2));
                            if count % 2 == 1 {
                                chars.next();
                                arg.push('"');
                            }
                        } else {
                            arg.push_str(&"\\".repeat(count));
                        }
                    }
                    '"' if quoted && chars.next_if_eq(&'"').is_some() => arg.push('"'),
                    '"' => quoted = !quoted,
                    c => arg.push(c),
                }
            }
            args.push(arg);
        }
    }

    fn escape(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    }
}

#[cfg(windows)]
mod backend {
    use std::os::windows::io::AsRawHandle;
    use std::process::Stdio;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        EVENT_MODIFY_STATE, OpenEventW, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        QueryFullProcessImageNameW, SetEvent, TerminateProcess, WaitForSingleObject,
    };

    use super::*;

    pub fn parse(text: &str) -> Option<Definition> {
        task::definition(text)
    }

    pub fn is_ours(text: &str) -> bool {
        task::is_ours(text)
    }

    fn var(name: &str) -> Result<String> {
        std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .with_context(|| format!("{name} is not set"))
    }

    /// Task names are shared by every user of the machine.
    fn name() -> Result<String> {
        Ok(format!("hc-inbox-server-{}", var("USERNAME")?))
    }

    pub fn render(definition: &Definition) -> Result<String> {
        let user = match var("USERDOMAIN") {
            Ok(domain) => format!("{domain}\\{}", var("USERNAME")?),
            Err(_) => var("USERNAME")?,
        };
        let root = var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        task::xml(
            definition,
            &endpoint::state_dir()?.join("server.log"),
            &endpoint::home()?,
            &user,
            &Path::new(&root).join(r"System32\conhost.exe"),
        )
    }

    /// A copy of the registered task's XML: Task Scheduler keeps its own where a user can't read
    /// it.
    pub fn definition_path() -> Result<PathBuf> {
        Ok(PathBuf::from(var("LOCALAPPDATA")?).join(r"hc-inbox\server-task.xml"))
    }

    /// Runs `script` in Windows PowerShell, with the task's name in `$env:HC_INBOX_TASK` and
    /// `env` in the environment, so neither needs quoting, and returns what it printed.
    fn powershell(script: &str, env: &[(&str, &str)]) -> Result<String> {
        let script = format!(
            "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'; \
             try {{ [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false) }} catch {{}}; \
             {script}; exit 0"
        );
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let output = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
            ])
            .arg("-EncodedCommand")
            .arg(base64(&utf16))
            .env("HC_INBOX_TASK", name()?)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .output()
            .context("run powershell.exe")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let error = Some(stderr.trim())
                .filter(|text| !text.is_empty())
                .unwrap_or(stdout.trim());
            bail!("Task Scheduler ({}): {error}", output.status);
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn base64(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let n = chunk
                .iter()
                .enumerate()
                .fold(0u32, |n, (i, byte)| n | u32::from(*byte) << (16 - 8 * i));
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(DIGITS[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    const IF_REGISTERED: &str = "$task = Get-ScheduledTask -TaskName $env:HC_INBOX_TASK -ErrorAction SilentlyContinue; if ($task)";

    /// The XML Task Scheduler has under the task's name.
    fn registered() -> Result<Option<String>> {
        let xml = powershell(
            &format!("{IF_REGISTERED} {{ Export-ScheduledTask -TaskName $env:HC_INBOX_TASK }}"),
            &[],
        )?;
        Ok(Some(xml).filter(|xml| !xml.trim().is_empty()))
    }

    /// Fails when Task Scheduler has a task of this name that this tool didn't register.
    pub fn check_owned() -> Result<()> {
        match registered()? {
            Some(xml) if !task::is_ours(&xml) => bail!(
                "Task Scheduler has a task named {} that hc-inbox-server didn't register; remove it first",
                name()?
            ),
            _ => Ok(()),
        }
    }

    pub fn check_install() -> Result<()> {
        check_owned()
    }

    fn task_state() -> Result<String> {
        let state = powershell(
            &format!("{IF_REGISTERED} {{ [string]$task.State }} else {{ 'not registered' }}"),
            &[],
        )?;
        Ok(state.trim().to_owned())
    }

    pub fn running() -> bool {
        task_state().is_ok_and(|state| state == "Running")
    }

    pub fn state() -> String {
        let state = task_state().unwrap_or_else(|err| format!("unknown: {err:#}"));
        match name() {
            Ok(name) => format!("task {name}: {state}"),
            Err(_) => state,
        }
    }

    pub fn install(service: &str) -> Result<PathBuf> {
        hc_inbox_server::create_private_dir(&endpoint::state_dir()?)?;
        let path = definition_path()?;
        write_service(&path, service)?;
        powershell(
            "Register-ScheduledTask -TaskName $env:HC_INBOX_TASK -Xml $env:HC_INBOX_TASK_XML -Force | Out-Null; \
             Start-ScheduledTask -TaskName $env:HC_INBOX_TASK",
            &[("HC_INBOX_TASK_XML", service)],
        )?;
        Ok(path)
    }

    pub fn uninstall() -> Result<PathBuf> {
        stop()?;
        powershell(
            &format!(
                "{IF_REGISTERED} {{ Unregister-ScheduledTask -TaskName $env:HC_INBOX_TASK -Confirm:$false }}"
            ),
            &[],
        )?;
        let path = definition_path()?;
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        Ok(path)
    }

    pub fn start() -> Result<()> {
        powershell("Start-ScheduledTask -TaskName $env:HC_INBOX_TASK", &[]).map(drop)
    }

    /// Stops the server that serves the installed service's socket, then ends the task. Ending
    /// the task only ends its console host, which leaves the server running.
    pub fn stop() -> Result<()> {
        if let Some(definition) = installed().ok().flatten()
            && let Ok(socket) = definition.socket()
            && let Some(pid) = server_pid(&socket)
        {
            stop_server(pid, &definition.exe)?;
        }
        powershell(
            &format!(
                "{IF_REGISTERED} {{ if ($task.State -eq 'Running') {{ Stop-ScheduledTask -TaskName $env:HC_INBOX_TASK }} }}"
            ),
            &[],
        )
        .map(drop)
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle is open and owned by this value.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The process that serves the pipe at `socket`.
    fn server_pid(socket: &Path) -> Option<u32> {
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(socket)
            .ok()?;
        let mut pid = 0;
        // SAFETY: the pipe is open for the call's duration.
        (unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } != 0).then_some(pid)
    }

    /// Asks the server `pid` to shut down as Ctrl+C would, through the event it waits on, and
    /// ends it if it is still running after [`STOP_TIMEOUT`]. Leaves alone a process that runs
    /// another program than `exe`, such as a server started by hand.
    fn stop_server(pid: u32, exe: &Path) -> Result<()> {
        // SAFETY: OpenProcess returns a handle we own, or null.
        let process = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        if process.is_null() {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("open the server's process {pid}"));
        }
        let process = Handle(process);
        let mut image = vec![0u16; 32 * 1024];
        let mut len = image.len() as u32;
        // SAFETY: the buffer holds `len` UTF-16 units.
        if unsafe {
            QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, image.as_mut_ptr(), &mut len)
        } == 0
        {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("find the program of process {pid}"));
        }
        let image = PathBuf::from(String::from_utf16_lossy(&image[..len as usize]));
        if !same_file(&image, exe) {
            return Ok(());
        }

        let event: Vec<u16> = hc_inbox_server::stop_event_name(pid)
            .encode_utf16()
            .chain([0])
            .collect();
        // SAFETY: the name is NUL-terminated; the handle comes back owned, or null.
        let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event.as_ptr()) };
        if !event.is_null() {
            let event = Handle(event);
            // SAFETY: the event is open with EVENT_MODIFY_STATE.
            unsafe { SetEvent(event.0) };
            let wait = STOP_TIMEOUT.as_millis() as u32;
            // SAFETY: the process is open with SYNCHRONIZE.
            if unsafe { WaitForSingleObject(process.0, wait) } == WAIT_OBJECT_0 {
                return Ok(());
            }
            eprintln!(
                "warning: the server did not stop within {}s; ending it",
                STOP_TIMEOUT.as_secs()
            );
        }
        // SAFETY: the process is open with PROCESS_TERMINATE.
        if unsafe { TerminateProcess(process.0, 1) } == 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("end the server's process {pid}"));
        }
        Ok(())
    }

    /// Where the installed task writes its log, else where an installed one would.
    fn log_path() -> Result<PathBuf> {
        let installed = std::fs::read_to_string(definition_path()?)
            .ok()
            .and_then(|xml| task::log(&xml));
        match installed {
            Some(log) => Ok(log),
            None => Ok(endpoint::state_dir()?.join("server.log")),
        }
    }

    pub fn log_hint() -> Result<String> {
        Ok(log_path()?.display().to_string())
    }

    /// Prints the log's last `lines` lines and, with `follow`, what is added to it after them.
    pub fn log(follow: bool, lines: usize) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};

        let log = log_path()?;
        let mut file = std::fs::File::open(&log).map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => anyhow::anyhow!("no log yet at {}", log.display()),
            _ => anyhow::Error::new(err).context(format!("read {}", log.display())),
        })?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)
            .with_context(|| format!("read {}", log.display()))?;
        let start = text
            .iter()
            .enumerate()
            .rev()
            .filter(|(at, byte)| **byte == b'\n' && at + 1 < text.len())
            .nth(lines.saturating_sub(1))
            .map_or(0, |(at, _)| at + 1);
        let start = if lines == 0 { text.len() } else { start };
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&text[start..])?;
        stdout.flush()?;
        if !follow {
            return Ok(());
        }
        let mut position = text.len() as u64;
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let len = file.metadata()?.len();
            if len < position {
                position = 0;
            }
            if len > position {
                file.seek(SeekFrom::Start(position))?;
                let mut added = Vec::new();
                file.read_to_end(&mut added)?;
                position += added.len() as u64;
                stdout.write_all(&added)?;
                stdout.flush()?;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn definition() -> Definition {
        Definition {
            exe: "/opt/hc inbox/hc-inbox-server".into(),
            config: "/home/me/100% <inbox>/server.toml".into(),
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
    const HOME: &str = "/home/me";

    #[test]
    fn the_launchd_agent_runs_the_server_with_its_config_environment_and_log() {
        let plist = launchd::plist(&definition(), Path::new(LOG), Path::new(HOME)).unwrap();
        assert!(plist.contains(
            "    <array>\n        <string>/opt/hc inbox/hc-inbox-server</string>\n        \
             <string>--config</string>\n        <string>/home/me/100% &lt;inbox&gt;/server.toml</string>\n    </array>"
        ));
        assert!(plist.contains(
            "<key>XDG_RUNTIME_DIR</key>\n        <string>/run/user/$UID &amp; co</string>"
        ));
        assert!(plist.contains("<key>WorkingDirectory</key>\n    <string>/home/me</string>"));
        assert!(plist.contains("<key>SuccessfulExit</key>\n        <false/>"));
        assert!(plist.contains(
            "<key>StandardErrorPath</key>\n    <string>/home/me/.local/state/hc-inbox/server.log</string>"
        ));
        assert!(plist.contains("<string>com.hc-inbox.server</string>"));
    }

    #[test]
    fn the_launchd_agent_leaves_out_an_empty_environment() {
        let bare = Definition {
            env: Vec::new(),
            ..definition()
        };
        let plist = launchd::plist(&bare, Path::new(LOG), Path::new(HOME)).unwrap();
        assert!(!plist.contains("EnvironmentVariables"));
        assert_eq!(launchd::definition(&plist), Some(bare));
    }

    #[test]
    fn the_definition_and_log_are_read_back_from_what_install_wrote() {
        let mut odd = definition();
        odd.exe = "/opt/a\"b\\c/$x %% <y>".into();
        odd.env.push(("EMPTY".into(), String::new()));
        for definition in [definition(), odd] {
            let plist = launchd::plist(&definition, Path::new(LOG), Path::new(HOME)).unwrap();
            assert_eq!(launchd::definition(&plist).as_ref(), Some(&definition));
            assert_eq!(
                launchd::value(&plist, "StandardErrorPath").as_deref(),
                Some(LOG)
            );
            let unit = systemd::unit(&definition).unwrap();
            assert_eq!(systemd::definition(&unit).as_ref(), Some(&definition));
        }
        assert_eq!(launchd::definition("<plist></plist>"), None);
        assert_eq!(
            systemd::definition("[Service]\nExecStart=\"/usr/bin/hc-inbox-server\"\n"),
            None
        );
        assert_eq!(
            systemd::definition("[Service]\nExecStart=/usr/bin/hc-inbox-server --config x\n"),
            None
        );
    }

    #[test]
    fn the_systemd_unit_quotes_its_command_and_environment() {
        let unit = systemd::unit(&definition()).unwrap();
        assert!(unit.contains(
            "ExecStart=\"/opt/hc inbox/hc-inbox-server\" \"--config\" \"/home/me/100%% <inbox>/server.toml\"\n"
        ));
        assert!(unit.contains("Environment=\"XDG_RUNTIME_DIR=/run/user/$UID & co\"\n"));
        assert!(unit.contains("WorkingDirectory=~\n"));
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
    fn install_resolves_a_relative_default_config_in_the_current_folder() {
        let cwd = tempfile::tempdir().unwrap();
        let default = PathBuf::from("cfg/hc-inbox/server.toml");
        let file = cwd.path().join(&default);
        let socket = cwd.path().join("inbox.sock");

        let plan = Plan::new(None, default.clone(), cwd.path()).unwrap();
        assert_eq!(plan.file, file);
        assert_eq!(backend::parse(&plan.service).unwrap().config, file);
        assert!(!file.exists());

        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("socket = {:?}\n", socket.to_str().unwrap())).unwrap();
        let plan = Plan::new(None, default.clone(), cwd.path()).unwrap();
        assert_eq!(plan.file, file);
        assert_eq!(plan.socket, socket);
        let installed = backend::parse(&plan.service).unwrap();
        assert_eq!(installed.config, file);
        assert_eq!(installed.socket().unwrap(), socket);
        assert!(
            installed
                .env
                .iter()
                .all(|(name, value)| name == "HC_SESSION" || Path::new(value).is_absolute())
        );

        let given = Plan::new(
            Some("./cfg/hc-inbox/server.toml".into()),
            "/elsewhere/server.toml".into(),
            cwd.path(),
        )
        .unwrap();
        assert_eq!(given.file, file);

        std::fs::write(&file, "socket = [").unwrap();
        assert!(Plan::new(None, default.clone(), cwd.path()).is_err());
        std::fs::write(&file, "db = \"inbox.redb\"\n").unwrap();
        assert!(Plan::new(None, default, cwd.path()).is_err());
    }

    #[test]
    fn stop_goes_ahead_without_the_socket_when_the_config_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("server.toml");
        let socket = dir.path().join("inbox.sock");
        let installed = Definition {
            exe: "/opt/bin/hc-inbox-server".into(),
            config: config.clone(),
            env: Vec::new(),
        };
        let stopping =
            |config_arg: Option<&Path>| stopping_socket(Ok(Some(installed.clone())), config_arg);

        std::fs::write(
            &config,
            format!("socket = {:?}\n", socket.to_str().unwrap()),
        )
        .unwrap();
        assert_eq!(stopping(None).unwrap().unwrap(), socket);
        assert_eq!(stopping(Some(&config)).unwrap().unwrap(), socket);

        std::fs::write(&config, "socket = [").unwrap();
        assert!(stopping(None).unwrap().is_err());
        std::fs::remove_file(&config).unwrap();
        assert!(stopping(None).unwrap().is_err());
        assert!(
            stopping_socket(Err(anyhow::anyhow!("unreadable")), None)
                .unwrap()
                .is_err()
        );

        assert!(stopping(Some(Path::new("/other/server.toml"))).is_err());
    }

    #[test]
    fn only_a_unit_ahead_in_the_search_path_overrides_a_loaded_one() {
        let unit_path = "/home/me/.config/systemd/user.control /run/user/1000/systemd/transient \
            /home/me/.config/systemd/user /etc/systemd/user /run/user/1000/systemd/user \
            /home/me/.local/share/systemd/user /usr/lib/systemd/user";
        let ours = Path::new("/home/me/.config/systemd/user");
        for loaded in [
            "/etc/systemd/user/hc-inbox-server.service",
            "/usr/lib/systemd/user/hc-inbox-server.service",
            "/home/me/.local/share/systemd/user/hc-inbox-server.service",
        ] {
            assert!(
                systemd::overrides(unit_path, ours, Path::new(loaded)),
                "{loaded}"
            );
        }
        for loaded in [
            "/run/user/1000/systemd/transient/hc-inbox-server.service",
            "/home/me/.config/systemd/user.control/hc-inbox-server.service",
            "/opt/units/hc-inbox-server.service",
        ] {
            assert!(
                !systemd::overrides(unit_path, ours, Path::new(loaded)),
                "{loaded}"
            );
        }
    }

    #[test]
    fn the_service_path_holds_nothing_or_a_file_this_tool_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service");
        let target = dir.path().join("target");
        let older_plist = format!(
            "<plist><dict><key>Label</key><string>{}</string><key>ProgramArguments</key>\
             <array><string>/opt/bin/hc-inbox-server</string></array></dict></plist>",
            launchd::LABEL
        );
        let older_unit = "[Unit]\nDocumentation=https://github.com/doitian/hc-inbox\n\n\
            [Service]\nExecStart=\"/opt/bin/hc-inbox-server\"\n";
        type IsOurs = fn(&str) -> bool;
        let backends: [(String, &str, IsOurs); 2] = [
            (
                launchd::plist(&definition(), Path::new(LOG), Path::new(HOME)).unwrap(),
                &older_plist,
                launchd::is_ours,
            ),
            (
                systemd::unit(&definition()).unwrap(),
                older_unit,
                systemd::is_ours,
            ),
        ];
        for (ours, older, is_ours) in backends {
            assert_eq!(read_service(&path, is_ours).unwrap(), None);

            std::fs::write(&path, &ours).unwrap();
            assert_eq!(read_service(&path, is_ours).unwrap().as_ref(), Some(&ours));
            std::fs::write(&path, older).unwrap();
            assert_eq!(
                read_service(&path, is_ours).unwrap().as_deref(),
                Some(older)
            );
            std::fs::write(&path, "[Service]\nExecStart=/usr/bin/other\n").unwrap();
            let err = read_service(&path, is_ours).unwrap_err().to_string();
            assert!(err.contains("not a service file"), "{err}");
            std::fs::remove_file(&path).unwrap();

            std::fs::write(&target, &ours).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            let err = read_service(&path, is_ours).unwrap_err().to_string();
            assert!(err.contains("is a link"), "{err}");
            assert_eq!(std::fs::read_link(&path).unwrap(), target);
            assert_eq!(std::fs::read_to_string(&target).unwrap(), ours);
            std::fs::remove_file(&path).unwrap();

            std::fs::create_dir(&path).unwrap();
            let err = read_service(&path, is_ours).unwrap_err().to_string();
            assert!(err.contains("is a folder"), "{err}");
            std::fs::remove_dir(&path).unwrap();

            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let err = read_service(&path, is_ours).unwrap_err().to_string();
            assert!(err.contains("not a regular file"), "{err}");
            drop(listener);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[test]
    fn writing_the_service_replaces_a_link_instead_of_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents/service");
        let target = dir.path().join("target");
        std::fs::write(&target, "theirs").unwrap();
        std::fs::create_dir(dir.path().join("agents")).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        write_service(&path, "ours").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        let metadata = std::fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o644);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ours");
    }

    #[test]
    fn same_file_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("unit"), "").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        assert!(same_file(&real.join("unit"), &dir.path().join("link/unit")));
        assert!(!same_file(
            &real.join("unit"),
            &dir.path().join("link/other")
        ));
        assert!(same_file(Path::new("/none/a"), Path::new("/none/a")));
    }

    #[test]
    fn launchctl_print_gives_the_loaded_plist() {
        let print = "gui/501/com.hc-inbox.server = {\n\tactive count = 1\n\tpath = /Library/LaunchAgents/com.hc-inbox.server.plist\n\ttype = LaunchAgent\n";
        assert_eq!(
            launchd::loaded_path(print),
            Some("/Library/LaunchAgents/com.hc-inbox.server.plist")
        );
        assert_eq!(launchd::loaded_path("gui/501/x = {\n}\n"), None);
    }

    #[test]
    fn the_unit_goes_in_the_user_folder_of_the_managers_search_path() {
        let home = Path::new(HOME);
        let usual = "/home/me/.config/systemd/user.control /run/user/1000/systemd/user.control \
            /run/user/1000/systemd/transient /run/user/1000/systemd/generator.early \
            /home/me/.config/systemd/user /etc/systemd/user /run/user/1000/systemd/user \
            /run/systemd/user /run/user/1000/systemd/generator /home/me/.local/share/systemd/user \
            /usr/local/share/systemd/user /usr/share/systemd/user /usr/lib/systemd/user\n";
        assert_eq!(
            systemd::unit_dir(usual, home).as_deref(),
            Some(Path::new("/home/me/.config/systemd/user"))
        );
        let moved = usual.replace("/home/me/.config/", "/home/me/dotfiles/");
        assert_eq!(
            systemd::unit_dir(&moved, home).as_deref(),
            Some(Path::new("/home/me/dotfiles/systemd/user"))
        );
        assert_eq!(
            systemd::unit_dir("/etc/systemd/user /usr/lib/systemd/user", home),
            None
        );
    }

    #[test]
    fn the_installed_socket_follows_edits_to_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("server.toml");
        let a = dir.path().join("a.sock");
        let b = dir.path().join("b.sock");
        std::fs::write(&config, format!("socket = {:?}\n", a.to_str().unwrap())).unwrap();
        let written = Definition {
            exe: "/opt/bin/hc-inbox-server".into(),
            config: config.clone(),
            env: vec![("HC_INBOX_SOCKET".into(), "/run/env.sock".into())],
        };
        let home = endpoint::home().unwrap();
        let plist = launchd::plist(&written, Path::new(LOG), &home).unwrap();
        let unit = systemd::unit(&written).unwrap();
        for installed in [
            launchd::definition(&plist).unwrap(),
            systemd::definition(&unit).unwrap(),
        ] {
            std::fs::write(&config, format!("socket = {:?}\n", a.to_str().unwrap())).unwrap();
            assert_eq!(installed.socket().unwrap(), a);
            std::fs::write(&config, format!("socket = {:?}\n", b.to_str().unwrap())).unwrap();
            assert_eq!(installed.socket().unwrap(), b);
            std::fs::write(&config, "").unwrap();
            assert_eq!(installed.socket().unwrap(), Path::new("/run/env.sock"));
            std::fs::write(&config, "socket = \"~/x.sock\"\n").unwrap();
            assert_eq!(installed.socket().unwrap(), home.join("x.sock"));
            std::fs::write(&config, "socket = \"run/x.sock\"\n").unwrap();
            assert_eq!(installed.socket().unwrap(), home.join("run/x.sock"));
        }
    }

    #[test]
    fn install_refuses_relative_paths() {
        let file = Path::new("/home/me/.config/hc-inbox/server.toml");
        let ok: Config = toml::from_str(
            r#"socket = "/run/inbox.sock"
db = "~/inbox.redb"
hc = "hc"
hc_bot = "/opt/bin/hc-bot"
"#,
        )
        .unwrap();
        check_paths(file, &ok).unwrap();

        let relative: Config = toml::from_str(
            r#"db = "./inbox.redb"
token_file = "token"
hc = "bin/hc"

[[feed]]
name = "ci"
url = "wss://example.com/ci"
transport = "websocket"
token_file = "secrets/ci"

[[notify]]
name = "desktop"
command = ["bin/notify", "{{ count }}"]

[[notify]]
name = "phone"
pushover = { token_file = "pushover/token", user_file = "~/pushover-user" }
"#,
        )
        .unwrap();
        let err = check_paths(file, &relative).unwrap_err().to_string();
        assert!(!err.contains("pushover-user"), "{err}");
        for part in [
            "db = \"./inbox.redb\"",
            "token_file = \"token\"",
            "hc = \"bin/hc\"",
            "token_file of feed ci = \"secrets/ci\"",
            "command of notify desktop = \"bin/notify\"",
            "token_file of notify phone = \"pushover/token\"",
        ] {
            assert!(err.contains(part), "{err}");
        }
    }

    #[test]
    fn the_health_probe_gives_up_on_a_server_that_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let queued = dir.path().join("queued.sock");
        let _queued = std::os::unix::net::UnixListener::bind(&queued).unwrap();
        let accepted = dir.path().join("accepted.sock");
        let listener = std::os::unix::net::UnixListener::bind(&accepted).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
            }
        });

        for socket in [&queued, &accepted] {
            let started = Instant::now();
            let err = health(socket, Duration::from_millis(300)).unwrap_err();
            assert!(err.to_string().contains("no answer"), "{err}");
            assert!(started.elapsed() < Duration::from_secs(2));

            let started = Instant::now();
            assert!(!wait_until(Duration::from_millis(700), |left| answers(
                socket, left
            )));
            assert!(started.elapsed() < Duration::from_millis(1500));
        }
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
    fn install_keeps_the_herdr_settings_with_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("herdr-app"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(
            bin.join("herdr-app"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        let kept = |herdr_app: &str| {
            let vars = [("HERDR_APP_HOME", "herdr"), (HERDR_APP_ENV, herdr_app)];
            kept_env(
                dir.path(),
                |name| {
                    vars.iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| value.to_string())
                },
                Some(&path),
            )
            .unwrap()
        };
        let home = (
            "HERDR_APP_HOME".to_string(),
            path_text(&dir.path().join("herdr")).unwrap(),
        );
        let app = |path: PathBuf| (HERDR_APP_ENV.to_string(), path_text(&path).unwrap());
        assert_eq!(
            kept("herdr-app"),
            [home.clone(), app(bin.join("herdr-app"))]
        );
        assert_eq!(
            kept("tools/herdr-app"),
            [home.clone(), app(dir.path().join("tools/herdr-app"))]
        );
        assert_eq!(
            kept("missing"),
            [home, (HERDR_APP_ENV.to_string(), "missing".to_string())]
        );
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

#[cfg(test)]
mod task_tests {
    use super::task::{definition, is_ours, log, quote, split, xml};
    use super::*;

    fn written() -> Definition {
        Definition {
            exe: r"C:\Program Files\hc inbox\hc-inbox-server.exe".into(),
            config: r"C:\Users\me\100% <inbox> & co\server.toml".into(),
            env: vec![
                ("HC_INBOX_SOCKET".into(), r"\\.\pipe\hc-inbox-me".into()),
                ("HERDR_APP_HOME".into(), r#"C:\a "quoted" dir\"#.into()),
                ("XDG_CONFIG_HOME".into(), "".into()),
            ],
        }
    }

    const LOG: &str = r"C:\Users\me\AppData\Local\hc-inbox\server.log";

    fn task() -> String {
        xml(
            &written(),
            Path::new(LOG),
            Path::new(r"C:\Users\me"),
            r"HOST\me",
            Path::new(r"C:\Windows\System32\conhost.exe"),
        )
        .unwrap()
    }

    #[test]
    fn the_task_runs_the_server_headless_at_logon_with_its_config_environment_and_log() {
        let task = task();
        assert!(
            task.contains("<LogonType>InteractiveToken</LogonType>"),
            "{task}"
        );
        assert!(task.contains("<UserId>HOST\\me</UserId>"), "{task}");
        assert!(task.contains("<Command>C:\\Windows\\System32\\conhost.exe</Command>"));
        assert!(task.contains("<WorkingDirectory>C:\\Users\\me</WorkingDirectory>"));
        assert!(task.contains("&lt;inbox&gt; &amp; co"), "{task}");
        assert_eq!(definition(&task), Some(written()));
        assert_eq!(log(&task).as_deref(), Some(Path::new(LOG)));
        assert!(is_ours(&task));
    }

    #[test]
    fn only_tasks_this_tool_registered_are_ours() {
        let exported = "<Task><RegistrationInfo><Description>hc-inbox server, \
            https://github.com/doitian/hc-inbox</Description></RegistrationInfo></Task>";
        assert!(is_ours(exported));
        let other = "<Task><RegistrationInfo><Description>other</Description></RegistrationInfo>\
            <Actions><Exec><Arguments>--headless C:\\other.exe</Arguments></Exec></Actions></Task>";
        assert!(!is_ours(other));
        assert_eq!(definition(other), None);
    }

    #[test]
    fn arguments_survive_the_command_line() {
        for arg in [
            "plain",
            "",
            "with space",
            r#"say "hi""#,
            r"C:\trailing\",
            r#"C:\a dir\"#,
            r#"back\\"quote"#,
            "tab\there",
            r"\\.\pipe\hc-inbox-me",
        ] {
            let quoted = quote(arg).unwrap();
            assert_eq!(
                split(&quoted),
                Some(vec![arg.to_owned()]),
                "{arg:?} as {quoted}"
            );
        }
        assert_eq!(
            split(r#"a  "b c"	d"#),
            Some(vec!["a".into(), "b c".into(), "d".into()])
        );
        assert!(quote("line\nbreak").is_err());
    }
}
