use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use hc_inbox_proto::endpoint;
use serde::{Deserialize, Serialize};

pub const SOUL_FILE: &str = "SOUL.md";
pub const CONFIG_FILE: &str = "bot.toml";

/// `hc-bot-<name>` must fit hc's limit of 32 characters for a terminal name.
const MAX_NAME_LEN: usize = 32 - "hc-bot-".len();

/// `bot.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub command: Vec<String>,
    /// Relative to the bot's folder, which is also the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gopass: Vec<GopassEnv>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
}

/// One `[[gopass]]` entry in `bot.toml`: reads a gopass secret and exports its first line (when `password` names an
/// environment variable) and any key-value fields listed in `map` (`gopass_field = "ENV_VAR"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GopassEnv {
    pub entry: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub map: BTreeMap<String, String>,
}

/// `[session]` in `bot.toml`: the arguments that start the agent in a session named by hc-bot and that resume it,
/// with `{session}` standing for the session's id. An empty `resume` turns resuming off. `missing` is what the agent
/// prints when it exits at start because it has no such session, `{session}` included: only then does hc-bot start
/// the bot in a new session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub start: Vec<String>,
    pub resume: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
}

const SESSION_ID: &str = "{session}";

struct Builtin {
    program: &'static str,
    start: &'static [&'static str],
    resume: &'static [&'static str],
    missing: Option<&'static str>,
    session_flags: &'static [&'static str],
    session_short: &'static [char],
    print_flags: &'static [&'static str],
    print_short: &'static [char],
}

impl Builtin {
    fn session(&self) -> Session {
        Session {
            start: self.start.iter().map(|arg| (*arg).into()).collect(),
            resume: self.resume.iter().map(|arg| (*arg).into()).collect(),
            missing: self.missing.map(str::to_owned),
        }
    }
}

const BUILTINS: &[Builtin] = &[
    Builtin {
        program: "claude",
        start: &["--session-id", SESSION_ID],
        resume: &["--resume", SESSION_ID],
        missing: Some("No conversation found with session ID: {session}"),
        session_flags: &[
            "--continue",
            "--resume",
            "--session-id",
            "--fork-session",
            "--from-pr",
            "--teleport",
        ],
        session_short: &['c', 'r'],
        print_flags: &["--print"],
        print_short: &['p'],
    },
    Builtin {
        program: "pi",
        start: &["--session-id", SESSION_ID],
        resume: &["--session", SESSION_ID],
        missing: Some("No session found matching '{session}'"),
        session_flags: &[
            "--continue",
            "--resume",
            "--session",
            "--session-id",
            "--fork",
            "--no-session",
        ],
        session_short: &['c', 'r'],
        print_flags: &["--print"],
        print_short: &['p'],
    },
    Builtin {
        program: "omp",
        start: &["--session-id", SESSION_ID],
        resume: &["--resume", SESSION_ID],
        missing: Some("Session \"{session}\" not found."),
        session_flags: &[
            "--continue",
            "--resume",
            "--session",
            "--session-id",
            "--fork",
            "--restore",
            "--no-session",
            "--goal",
            "--from-claude",
            "--from-codex",
            "--from-agy",
        ],
        session_short: &['c', 'r'],
        print_flags: &["--print"],
        print_short: &['p'],
    },
    Builtin {
        program: "agy",
        start: &[],
        resume: &["--continue"],
        missing: None,
        session_flags: &["--continue", "--conversation", "--resume"],
        session_short: &['c', 'r'],
        print_flags: &["--print", "--prompt"],
        print_short: &['p'],
    },
];

#[derive(Debug)]
pub struct Bot {
    pub name: String,
    pub dir: PathBuf,
}

pub fn bots_dir() -> Result<PathBuf> {
    Ok(endpoint::config_dir()?.join("bots"))
}

/// The name is also an hc label value and part of a terminal name, so it keeps to what both accept.
pub fn validate_name(name: &str) -> Result<()> {
    let valid_chars = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if name.is_empty() || name.len() > MAX_NAME_LEN || !valid_chars || name.starts_with('-') {
        bail!(
            "invalid bot name {name:?}: use 1-{MAX_NAME_LEN} of a-z, 0-9, - and _, not starting with -"
        );
    }
    Ok(())
}

/// The name goes before the command as `env NAME=VALUE`, so it must not look like an option of `env`.
pub fn validate_env(key: &str) -> Result<()> {
    let mut chars = key.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        bail!("invalid environment variable name {key:?}: use letters, digits and _");
    }
    Ok(())
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.command.is_empty() {
            bail!("command is empty");
        }
        self.env.keys().try_for_each(|key| validate_env(key))?;
        for gopass in &self.gopass {
            gopass.validate()?;
        }
        if let Some(session) = &self.session
            && !session.resume.is_empty()
        {
            for (key, args) in [("start", &session.start), ("resume", &session.resume)] {
                if !args.iter().any(|arg| arg.contains(SESSION_ID)) {
                    bail!("session.{key} must pass the session's id as {SESSION_ID}");
                }
            }
            if session.missing.as_deref() == Some("") {
                bail!("session.missing is empty: leave it out instead");
            }
        }
        Ok(())
    }

    /// The command's own arguments, up to the `--` that ends its options.
    fn options(&self) -> &[String] {
        let args = self.command.get(1..).unwrap_or_default();
        let end = args
            .iter()
            .position(|arg| arg == "--")
            .unwrap_or(args.len());
        &args[..end]
    }

    fn builtin(&self) -> Option<&'static Builtin> {
        let program = self
            .command
            .first()
            .and_then(|program| Path::new(program).file_name())?;
        BUILTINS.iter().find(|agent| program == agent.program)
    }

    /// The flag that keeps hc-bot from managing the bot's session: one in its command that already picks the
    /// session, such as `-c`, when bot.toml has no `[session]`. Such a bot starts as its command says, as it did before
    /// hc-bot resumed sessions.
    pub fn session_flag(&self) -> Option<&str> {
        let agent = self.builtin()?;
        self.flag(agent.session_flags, agent.session_short)
    }

    /// `-p` or `--print` in a known agent's command without `[session]`: a one-shot agent takes each message as its
    /// prompt, which a resumed bot, typed into once it is up, can't. Such a bot starts afresh each time, as it did
    /// before hc-bot resumed sessions.
    pub fn print_flag(&self) -> Option<&str> {
        let agent = self.builtin()?;
        self.flag(agent.print_flags, agent.print_short)
    }

    /// The first of the command's options that is one of `long`, or a cluster of short flags with one of `short`.
    fn flag(&self, long: &[&str], short: &[char]) -> Option<&str> {
        if self.session.is_some() {
            return None;
        }
        self.options().iter().map(String::as_str).find(|arg| {
            let flag = arg.split_once('=').map_or(*arg, |(flag, _)| flag);
            long.contains(&flag)
                || (arg.len() > 1
                    && arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg[1..].chars().all(|c| c.is_ascii_alphabetic())
                    && arg[1..].contains(short))
        })
    }

    /// The command with `args` among its options: before its `--`, so the agent reads them as flags, else at the end.
    pub fn command_with(&self, args: Vec<String>) -> Vec<String> {
        let end = 1 + self.options().len();
        let mut command = self.command.clone();
        command.splice(end..end, args);
        command
    }

    /// How the agent names and resumes its session: `[session]`, else the built-in flags of a known agent. None when
    /// the bot starts afresh each time.
    pub fn session(&self) -> Option<Session> {
        if let Some(session) = &self.session {
            return (!session.resume.is_empty()).then(|| session.clone());
        }
        let agent = self.builtin()?;
        (self.session_flag().is_none() && self.print_flag().is_none()).then(|| agent.session())
    }
}

impl GopassEnv {
    pub fn validate(&self) -> Result<()> {
        if self.entry.trim().is_empty() {
            bail!("gopass.entry is empty");
        }
        if self.password.is_none() && self.map.is_empty() {
            bail!(
                "gopass entry {:?} sets neither password nor map",
                self.entry
            );
        }
        let mut targets = BTreeSet::new();
        if let Some(var) = &self.password {
            validate_env(var)?;
            targets.insert(var.as_str());
        }
        for (field, var) in &self.map {
            if field.trim().is_empty() {
                bail!(
                    "gopass entry {:?} has an empty field name in map",
                    self.entry
                );
            }
            validate_env(var)?;
            if !targets.insert(var.as_str()) {
                bail!(
                    "gopass entry {:?} maps multiple fields to environment variable {var:?}",
                    self.entry
                );
            }
        }
        Ok(())
    }
}

impl Session {
    pub fn start_args(&self, id: &str) -> Vec<String> {
        with_id(&self.start, id)
    }

    pub fn resume_args(&self, id: &str) -> Vec<String> {
        with_id(&self.resume, id)
    }

    pub fn missing(&self, id: &str) -> Option<String> {
        self.missing
            .as_ref()
            .map(|missing| missing.replace(SESSION_ID, id))
    }
}

fn with_id(args: &[String], id: &str) -> Vec<String> {
    args.iter().map(|arg| arg.replace(SESSION_ID, id)).collect()
}

pub fn new_session_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Bot {
    pub fn new(name: &str) -> Result<Self> {
        validate_name(name)?;
        Ok(Bot {
            name: name.to_owned(),
            dir: bots_dir()?.join(name),
        })
    }

    /// A bot that exists: its folder has both SOUL.md and bot.toml.
    pub fn open(name: &str) -> Result<Self> {
        let bot = Self::new(name)?;
        if !bot.dir.is_dir() {
            bail!("no bot named {name}: {} does not exist", bot.dir.display());
        }
        if let Some(missing) = missing_file(&bot.dir) {
            bail!(
                "{} is not a bot: it has no {missing} (a bot needs {SOUL_FILE} and {CONFIG_FILE})",
                bot.dir.display()
            );
        }
        Ok(bot)
    }

    pub fn list() -> Result<Vec<Bot>> {
        let dir = bots_dir()?;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", dir.display())),
        };
        let mut bots = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_name(&name).is_ok() && missing_file(&entry.path()).is_none() {
                bots.push(Bot {
                    name,
                    dir: entry.path(),
                });
            }
        }
        bots.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(bots)
    }

    pub fn create(&self, config: &Config, soul: &str) -> Result<()> {
        config.validate()?;
        let _lock = self.lock()?;
        self.create_dir()?;
        self.forget_session()?;
        fs::write(self.soul_path(), soul)
            .with_context(|| format!("writing {}", self.soul_path().display()))?;
        fs::write(self.config_path(), toml::to_string(config)?)
            .with_context(|| format!("writing {}", self.config_path().display()))
    }

    /// Creates the bot as a copy of `source`, a folder with SOUL.md and a valid bot.toml, and everything else in it.
    /// The copy is made in a hidden folder beside the bots, which `list` and the bot commands pass over, and renamed to
    /// the bot's name only once it is complete, so nobody can start a half-copied bot.
    pub fn copy_from(&self, source: &Path) -> Result<()> {
        if !source.is_dir() {
            bail!("{} is not a folder", source.display());
        }
        if let Some(missing) = missing_file(source) {
            bail!(
                "{} is not a bot: it has no {missing} (a bot needs {SOUL_FILE} and {CONFIG_FILE})",
                source.display()
            );
        }
        let template = Bot {
            name: self.name.clone(),
            dir: source.to_owned(),
        };
        template.config()?;
        let source = source
            .canonicalize()
            .with_context(|| format!("reading {}", source.display()))?;
        let parent = self.dir.parent().expect("a bot folder has a parent");
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let target = parent
            .canonicalize()
            .with_context(|| format!("reading {}", parent.display()))?
            .join(&self.name);
        if target.starts_with(&source) {
            bail!(
                "{} is inside {}: copy from another folder",
                self.dir.display(),
                source.display()
            );
        }
        let _lock = self.lock()?;
        self.check_free()?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let staging = parent.join(format!(".{}.{}.{stamp}.new", self.name, process::id()));
        fs::create_dir(&staging).with_context(|| format!("creating {}", staging.display()))?;
        let copied = copy_dir(&source, &staging).and_then(|()| {
            self.check_free()?;
            fs::rename(&staging, &self.dir).with_context(|| {
                format!("renaming {} to {}", staging.display(), self.dir.display())
            })?;
            self.forget_session().map(drop)
        });
        if copied.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        copied
    }

    fn check_free(&self) -> Result<()> {
        match fs::symlink_metadata(&self.dir) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).with_context(|| format!("reading {}", self.dir.display())),
            Ok(_) => self.exists_error(),
        }
    }

    fn exists_error(&self) -> Result<()> {
        match missing_file(&self.dir) {
            None => bail!("bot {} already exists in {}", self.name, self.dir.display()),
            Some(_) => bail!(
                "{} already exists and is not a bot: move it away first",
                self.dir.display()
            ),
        }
    }

    fn create_dir(&self) -> Result<()> {
        match fs::create_dir(&self.dir) {
            Err(err) if err.kind() == ErrorKind::AlreadyExists => self.exists_error(),
            result => result.with_context(|| format!("creating {}", self.dir.display())),
        }
    }

    /// A lock on the bot's name, held until the file is dropped. Commands that create, start, stop or remove the bot
    /// hold it, so a removal can't slip in while a send starts the bot, and two creations can't race for one name. The
    /// lock file sits beside the bot's folder, so it outlives a removal and a waiting command finds the bot gone.
    fn lock(&self) -> Result<File> {
        let parent = self.dir.parent().expect("a bot folder has a parent");
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let path = parent.join(format!("{}.lock", self.name));
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(file)
    }

    pub fn remove(&self) -> Result<()> {
        fs::remove_dir_all(&self.dir)
            .with_context(|| format!("removing {}", self.dir.display()))?;
        self.forget_session().map(drop)
    }

    /// The id of the agent's session sits beside the bot's folder, like the lock, so a copy of the folder doesn't
    /// take the session with it.
    fn session_path(&self) -> PathBuf {
        let parent = self.dir.parent().expect("a bot folder has a parent");
        parent.join(format!("{}.session", self.name))
    }

    /// The id of the session the bot's last start began, if any.
    pub fn session_id(&self) -> Result<Option<String>> {
        let path = self.session_path();
        match fs::read_to_string(&path) {
            Ok(id) => Ok(Some(id.trim().to_owned()).filter(|id| !id.is_empty())),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save_session_id(&self, id: &str) -> Result<()> {
        let path = self.session_path();
        fs::write(&path, format!("{id}\n")).with_context(|| format!("writing {}", path.display()))
    }

    /// Whether there was a session to forget.
    pub fn forget_session(&self) -> Result<bool> {
        let path = self.session_path();
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).with_context(|| format!("removing {}", path.display())),
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    pub fn soul_path(&self) -> PathBuf {
        self.dir.join(SOUL_FILE)
    }

    pub fn config(&self) -> Result<Config> {
        let path = self.config_path();
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        config
            .validate()
            .with_context(|| format!("in {}", path.display()))?;
        Ok(config)
    }

    pub fn soul(&self) -> Result<String> {
        fs::read_to_string(self.soul_path())
            .with_context(|| format!("reading {}", self.soul_path().display()))
    }

    pub fn cwd(&self, config: &Config) -> Result<PathBuf> {
        match &config.cwd {
            None => Ok(self.dir.clone()),
            Some(cwd) => Ok(self.dir.join(expand_home(cwd)?)),
        }
    }
}

/// A folder is a bot only when it has both SOUL.md and bot.toml. The first of them it lacks.
pub fn missing_file(dir: &Path) -> Option<&'static str> {
    [SOUL_FILE, CONFIG_FILE]
        .into_iter()
        .find(|file| !dir.join(file).is_file())
}

/// Files and folders only: a link could point outside the folder, or back into it.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    let entries = fs::read_dir(from).with_context(|| format!("reading {}", from.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", from.display()))?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry
            .file_type()
            .with_context(|| format!("reading {}", source.display()))?;
        if kind.is_dir() {
            fs::create_dir(&target).with_context(|| format!("creating {}", target.display()))?;
            copy_dir(&source, &target)?;
        } else if kind.is_file() {
            fs::copy(&source, &target)
                .with_context(|| format!("copying {} to {}", source.display(), target.display()))?;
        } else {
            bail!(
                "cannot copy {}: only files and folders are copied",
                source.display()
            );
        }
    }
    Ok(())
}

/// A bot that exists, with the lock on its name.
pub fn open_locked(name: &str) -> Result<(Bot, File)> {
    let file = Bot::open(name)?.lock()?;
    Ok((Bot::open(name)?, file))
}

pub fn expand_home(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Ok(endpoint::home()?.join(rest)),
        Err(_) => Ok(path.to_owned()),
    }
}

/// The bot's first prompt: its instructions, then the message, if any.
pub fn first_prompt(soul: &str, message: Option<&str>) -> String {
    let soul = soul.trim_end();
    match message {
        None => soul.to_owned(),
        Some(message) if soul.is_empty() => message.to_owned(),
        Some(message) => format!("{soul}\n\n{message}"),
    }
}

pub fn default_soul(name: &str) -> String {
    include_str!("default-soul.md").replace("{name}", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fit_hc_labels_and_terminal_names() {
        for name in ["triage", "ci-watch", "a_1", &"x".repeat(25)] {
            validate_name(name).unwrap();
        }
        for name in [
            "",
            "Triage",
            "a b",
            "../x",
            "x/y",
            "-x",
            "a=b",
            &"x".repeat(26),
        ] {
            assert!(validate_name(name).is_err(), "{name:?} should be refused");
        }
    }

    #[test]
    fn config_round_trips_without_empty_fields() {
        let config = Config {
            command: vec!["claude".into(), "--permission-mode".into(), "auto".into()],
            cwd: None,
            env: BTreeMap::new(),
            gopass: Vec::new(),
            session: None,
        };
        let text = toml::to_string(&config).unwrap();
        assert_eq!(
            text,
            "command = [\"claude\", \"--permission-mode\", \"auto\"]\n"
        );
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn env_names_cannot_pass_for_env_options() {
        for key in ["PATH", "_X", "a1"] {
            validate_env(key).unwrap();
        }
        for key in ["", "-i", "1A", "A=B", "A B"] {
            assert!(validate_env(key).is_err(), "{key:?} should be refused");
        }
    }

    #[test]
    fn claude_resumes_its_session_by_default() {
        let config: Config =
            toml::from_str(r#"command = ["/usr/local/bin/claude", "--model", "opus"]"#).unwrap();
        let session = config.session().unwrap();
        assert_eq!(session.start_args("u1"), ["--session-id", "u1"]);
        assert_eq!(session.resume_args("u1"), ["--resume", "u1"]);
        assert_eq!(
            session.missing("u1").as_deref(),
            Some("No conversation found with session ID: u1")
        );
        let other: Config = toml::from_str(r#"command = ["codex", "-c", "model=o3"]"#).unwrap();
        assert_eq!(other.session(), None);
        assert_eq!(other.session_flag(), None);
    }

    #[test]
    fn known_agents_resume_their_sessions_by_default() {
        let pi: Config =
            toml::from_str(r#"command = ["/usr/local/bin/pi", "--model", "opus"]"#).unwrap();
        let session = pi.session().unwrap();
        assert_eq!(session.start_args("u1"), ["--session-id", "u1"]);
        assert_eq!(session.resume_args("u1"), ["--session", "u1"]);
        assert_eq!(
            session.missing("u1").as_deref(),
            Some("No session found matching 'u1'")
        );

        let omp: Config = toml::from_str(r#"command = ["omp", "--model", "opus"]"#).unwrap();
        let session = omp.session().unwrap();
        assert_eq!(session.start_args("u1"), ["--session-id", "u1"]);
        assert_eq!(session.resume_args("u1"), ["--resume", "u1"]);
        assert_eq!(
            session.missing("u1").as_deref(),
            Some("Session \"u1\" not found.")
        );

        let agy: Config = toml::from_str(r#"command = ["agy", "--model", "pro"]"#).unwrap();
        let session = agy.session().unwrap();
        assert!(session.start_args("u1").is_empty());
        assert_eq!(session.resume_args("u1"), ["--continue"]);
        assert_eq!(session.missing("u1"), None);
    }

    #[test]
    fn known_agents_keep_a_session_their_command_picks() {
        for (command, flag) in [
            (&["pi", "-c"][..], "-c"),
            (&["pi", "--session", "abc"], "--session"),
            (&["omp", "-r", "abc"], "-r"),
            (&["omp", "--restore", "abc"], "--restore"),
            (&["agy", "--conversation", "abc"], "--conversation"),
            (&["agy", "-r", "abc"], "-r"),
        ] {
            let config = Config {
                command: command.iter().map(|arg| arg.to_string()).collect(),
                cwd: None,
                env: BTreeMap::new(),
                gopass: Vec::new(),
                session: None,
            };
            assert_eq!(config.session_flag(), Some(flag), "{command:?}");
            assert_eq!(config.session(), None, "{command:?}");
        }
        for (command, agent) in [
            (&["pi", "-p"][..], "pi"),
            (&["omp", "-p"], "omp"),
            (&["agy", "-p"], "agy"),
        ] {
            let config = Config {
                command: command.iter().map(|arg| arg.to_string()).collect(),
                cwd: None,
                env: BTreeMap::new(),
                gopass: Vec::new(),
                session: None,
            };
            assert!(config.print_flag().is_some(), "{agent}: {command:?}");
            assert_eq!(config.session(), None, "{agent}: {command:?}");
        }
    }

    #[test]
    fn a_command_that_picks_its_session_keeps_it() {
        for picks in [
            &["claude", "-p", "-c"][..],
            &["claude", "--continue"],
            &["claude", "-pc"],
            &["claude", "-r", "abc"],
            &["claude", "--resume=abc"],
            &["claude", "--session-id", "u1"],
            &["claude", "--fork-session"],
        ] {
            let config = Config {
                command: picks.iter().map(|arg| arg.to_string()).collect(),
                cwd: None,
                env: BTreeMap::new(),
                gopass: Vec::new(),
                session: None,
            };
            assert!(config.session_flag().is_some(), "{picks:?}");
            assert_eq!(config.session(), None, "{picks:?}");
        }
        let overridden: Config =
            toml::from_str("command = [\"claude\", \"-c\"]\n[session]\nstart = []\nresume = []\n")
                .unwrap();
        assert_eq!(overridden.session_flag(), None);
        for print in [
            &["claude", "-p"][..],
            &["claude", "--print"],
            &["claude", "-dp"],
        ] {
            let config = Config {
                command: print.iter().map(|arg| arg.to_string()).collect(),
                cwd: None,
                env: BTreeMap::new(),
                gopass: Vec::new(),
                session: None,
            };
            assert!(config.print_flag().is_some(), "{print:?}");
            assert_eq!(config.session_flag(), None, "{print:?}");
            assert_eq!(config.session(), None, "{print:?}");
        }
        let prompt: Config = toml::from_str(r#"command = ["claude", "--", "-c"]"#).unwrap();
        assert_eq!(prompt.session_flag(), None);
        assert!(prompt.session().is_some());
    }

    #[test]
    fn session_flags_go_before_the_end_of_options() {
        let args = || vec!["--resume".to_owned(), "u1".to_owned()];
        let ended: Config = toml::from_str(r#"command = ["claude", "--x", "--", "y"]"#).unwrap();
        assert_eq!(
            ended.command_with(args()),
            ["claude", "--x", "--resume", "u1", "--", "y"]
        );
        let open: Config = toml::from_str(r#"command = ["claude", "--x"]"#).unwrap();
        assert_eq!(
            open.command_with(args()),
            ["claude", "--x", "--resume", "u1"]
        );
    }

    #[test]
    fn session_settings_override_the_default() {
        let config: Config = toml::from_str(
            "command = [\"agent\"]\n[session]\nstart = [\"--id={session}\"]\nresume = [\"--resume\", \"{session}\"]\n",
        )
        .unwrap();
        config.validate().unwrap();
        let session = config.session().unwrap();
        assert_eq!(session.start_args("u1"), ["--id=u1"]);
        assert_eq!(session.resume_args("u1"), ["--resume", "u1"]);

        let off: Config =
            toml::from_str("command = [\"claude\"]\n[session]\nstart = []\nresume = []\n").unwrap();
        off.validate().unwrap();
        assert_eq!(off.session(), None);

        let empty: Config = toml::from_str(
            "command = [\"agent\"]\n[session]\nstart = [\"{session}\"]\nresume = [\"{session}\"]\nmissing = \"\"\n",
        )
        .unwrap();
        assert!(empty.validate().is_err());

        let unnamed: Config = toml::from_str(
            "command = [\"agent\"]\n[session]\nstart = []\nresume = [\"--continue\"]\n",
        )
        .unwrap();
        assert!(unnamed.validate().is_err());
    }

    #[test]
    fn config_needs_a_command() {
        let config: Config = toml::from_str("command = []").unwrap();
        assert!(config.validate().is_err());
    }

    #[test]
    fn first_prompt_puts_the_message_after_the_instructions() {
        assert_eq!(
            first_prompt("Be brief.\n", Some("\"hi\"")),
            "Be brief.\n\n\"hi\""
        );
        assert_eq!(first_prompt("Be brief.\n", None), "Be brief.");
        assert_eq!(first_prompt("", Some("\"hi\"")), "\"hi\"");
    }

    #[test]
    fn default_soul_names_the_bot() {
        let soul = default_soul("ci-watch");
        assert!(soul.contains("ci-watch"));
        assert!(!soul.contains("{name}"));
    }

    #[test]
    fn gopass_config_validates_entries_and_env_names() {
        let ok: Config = toml::from_str(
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
        ok.validate().unwrap();
        assert_eq!(ok.gopass.len(), 1);
        assert_eq!(ok.gopass[0].entry, "bots/slack");
        assert_eq!(ok.gopass[0].password.as_deref(), Some("SLACK_TOKEN"));
        assert_eq!(
            ok.gopass[0].map.get("signing_secret").map(String::as_str),
            Some("SLACK_SIGNING_SECRET")
        );

        for invalid in [
            "command = [\"claude\"]\n[[gopass]]\nentry = \"\"\npassword = \"A\"\n",
            "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\n",
            "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\npassword = \"-BAD\"\n",
            "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\nmap = { \"\" = \"A\" }\n",
            "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\nmap = { user = \"1BAD\" }\n",
            "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\npassword = \"TOKEN\"\nmap = { token = \"TOKEN\" }\n",
            "command = [\"claude\"]\n[[gopass]]\nentry = \"bots/slack\"\nmap = { a = \"SAME\", b = \"SAME\" }\n",
        ] {
            let config: Config = toml::from_str(invalid).unwrap();
            assert!(config.validate().is_err(), "{invalid:?} should be refused");
        }
    }
}
