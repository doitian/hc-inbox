use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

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
}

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
        self.env.keys().try_for_each(|key| validate_env(key))
    }
}

impl Bot {
    pub fn new(name: &str) -> Result<Self> {
        validate_name(name)?;
        Ok(Bot {
            name: name.to_owned(),
            dir: bots_dir()?.join(name),
        })
    }

    /// A bot that exists.
    pub fn open(name: &str) -> Result<Self> {
        let bot = Self::new(name)?;
        if !bot.config_path().is_file() {
            bail!(
                "no bot named {name}: {} does not exist",
                bot.config_path().display()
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
            if validate_name(&name).is_ok() && entry.path().join(CONFIG_FILE).is_file() {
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
        let parent = self.dir.parent().expect("a bot folder has a parent");
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        match fs::create_dir(&self.dir) {
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                bail!("bot {} already exists in {}", self.name, self.dir.display())
            }
            result => result.with_context(|| format!("creating {}", self.dir.display()))?,
        }
        fs::write(self.soul_path(), soul)
            .with_context(|| format!("writing {}", self.soul_path().display()))?;
        fs::write(self.config_path(), toml::to_string(config)?)
            .with_context(|| format!("writing {}", self.config_path().display()))
    }

    pub fn remove(&self) -> Result<()> {
        fs::remove_dir_all(&self.dir).with_context(|| format!("removing {}", self.dir.display()))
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

    /// An empty string when SOUL.md is missing.
    pub fn soul(&self) -> Result<String> {
        match fs::read_to_string(self.soul_path()) {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(String::new()),
            result => result.with_context(|| format!("reading {}", self.soul_path().display())),
        }
    }

    pub fn cwd(&self, config: &Config) -> Result<PathBuf> {
        match &config.cwd {
            None => Ok(self.dir.clone()),
            Some(cwd) => Ok(self.dir.join(expand_home(cwd)?)),
        }
    }
}

/// A bot that exists, with a lock on its name held until the file is dropped. Commands that start, stop or remove
/// the bot hold it, so a removal can't slip in while a send starts the bot. The lock file sits beside the bot's
/// folder, so it outlives a removal and a waiting command finds the bot gone.
pub fn open_locked(name: &str) -> Result<(Bot, File)> {
    let bot = Bot::open(name)?;
    let parent = bot.dir.parent().expect("a bot folder has a parent");
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let path = parent.join(format!("{name}.lock"));
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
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
}
