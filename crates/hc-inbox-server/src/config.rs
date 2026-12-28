use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::endpoint;
use jiff::{SignedDuration, Span, SpanRelativeTo};
use serde::Deserialize;

pub use crate::forward::{ForwardConfig, MatchConfig};
pub use crate::linear::LinearConfig;
pub use crate::notify::{NotifyConfig, PushoverConfig};

/// The variable that names the hc program, which hc-bot reads too.
pub const HC_ENV: &str = "HC_INBOX_HC";
/// A path to `herdr-app`, which hc-bot uses to name the Herdr tabs of bots.
pub const HERDR_APP_ENV: &str = "HC_INBOX_HERDR_APP";
/// A path to `gopass`, which hc-bot uses to read `[[gopass]]` bot environment entries.
pub const GOPASS_ENV: &str = "HC_INBOX_GOPASS";

/// `~/.config/hc-inbox/server.toml`. Every field is optional.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The Unix socket, or on Windows the named pipe. Defaults to `$HC_INBOX_SOCKET`, else the
    /// platform default.
    pub socket: Option<PathBuf>,
    /// The redb file. Defaults to `~/.local/state/hc-inbox/inbox.redb` (`%LOCALAPPDATA%\hc-inbox\…`
    /// on Windows).
    pub db: Option<PathBuf>,
    /// Also serve on TCP, with a bearer token, such as `127.0.0.1:7317`.
    pub listen: Option<SocketAddr>,
    /// The environment variable holding the TCP token. Defaults to `HC_INBOX_TOKEN`.
    pub token_env: Option<String>,
    /// A file holding the TCP token; takes precedence over `token_env`.
    pub token_file: Option<PathBuf>,
    /// The `[[feed]]` tables.
    #[serde(rename = "feed")]
    pub feeds: Vec<FeedConfig>,
    /// The `[[forward]]` rules, checked in order.
    #[serde(rename = "forward")]
    pub forwards: Vec<ForwardConfig>,
    /// The `[[notify]]` methods that tell the user a message is waiting for them.
    #[serde(rename = "notify")]
    pub notifies: Vec<NotifyConfig>,
    /// How long a message is pending before a notification tells of it, such as `15m` (the default) or `1h 30m`.
    #[serde(deserialize_with = "duration")]
    pub notify_after: Option<SignedDuration>,
    /// The least time between two notifications of one method. Defaults to `5m`.
    #[serde(deserialize_with = "duration")]
    pub notify_interval: Option<SignedDuration>,
    /// How long a done message is kept after its last update, such as `30d` (the default) or `12w`.
    #[serde(deserialize_with = "duration")]
    pub purge_after: Option<SignedDuration>,
    /// The least time between two purges of done messages. Defaults to `7d`.
    #[serde(deserialize_with = "duration")]
    pub purge_interval: Option<SignedDuration>,
    /// The hc program that delivers to `hc` addresses. Defaults to `$HC_INBOX_HC`, else `hc` on the `PATH`.
    pub hc: Option<PathBuf>,
    /// The hc-bot program that delivers to `bot` addresses. Defaults to `hc-bot` on the `PATH`.
    pub hc_bot: Option<PathBuf>,
    /// The environment variable holding the key that signs `http` deliveries. Defaults to
    /// `HC_INBOX_HTTP_SECRET`.
    pub http_secret_env: Option<String>,
    /// A file holding that key; takes precedence over `http_secret_env`.
    pub http_secret_file: Option<PathBuf>,
    /// Optional `[linear]` integration settings.
    pub linear: Option<LinearConfig>,
}

/// The variable holding the key that signs `http` deliveries, unless `http_secret_env` names another.
pub const HTTP_SECRET_ENV: &str = "HC_INBOX_HTTP_SECRET";

/// One `[[feed]]`: a stream the server subscribes to, each item becoming a message with
/// source `feed:<name>`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedConfig {
    pub name: String,
    /// `http(s)://` or `ws(s)://`; a websocket feed turns `http` into `ws`.
    pub url: String,
    pub transport: Transport,
    /// The environment variable holding the feed's bearer token.
    pub token_env: Option<String>,
    /// A file holding the feed's bearer token; takes precedence over `token_env`.
    pub token_file: Option<PathBuf>,
    /// A JSON pointer to the title in the item. Defaults to a one-line form of the item.
    pub title: Option<String>,
    /// A template that renders the title from the item, in place of `title`.
    pub title_template: Option<String>,
    /// What a title of several lines keeps. Defaults to its first line.
    pub title_lines: Option<TitleLines>,
    /// A JSON pointer to the body in the item. Defaults to the whole item, pretty-printed.
    pub body: Option<String>,
    /// A template that renders the body from the item, in place of `body`.
    pub body_template: Option<String>,
    /// A template that renders the message's link from the item.
    pub url_template: Option<String>,
    /// A JSON pointer to the item id that replay protection uses, for transports that carry
    /// no id of their own.
    pub id: Option<String>,
    /// `ndjson`: a JSON pointer (or top-level field name) to each item's cursor. The last one
    /// is the checkpoint, sent back as `?after=` on reconnect, and the item id unless `id` is
    /// set.
    pub cursor_field: Option<String>,
    /// `raw`: whether each line (the default) or each chunk is an item.
    pub split: Option<Split>,
    /// `websocket`: whether the feed speaks the hc-inbox-webhook acknowledgement protocol.
    /// Defaults to true; false makes each text frame an item.
    pub ack: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Websocket,
    Sse,
    Ndjson,
    Raw,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleLines {
    /// The first line that isn't blank.
    #[default]
    First,
    /// Every line that isn't blank, trimmed and joined with spaces.
    Join,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Split {
    #[default]
    Line,
    Chunk,
}

impl Config {
    /// `notify_after` and `notify_interval`, with their defaults.
    pub fn notify_timing(&self) -> crate::notify::Timing {
        let default = crate::notify::Timing::default();
        crate::notify::Timing {
            after: self.notify_after.unwrap_or(default.after),
            interval: self.notify_interval.unwrap_or(default.interval),
        }
    }

    /// `purge_after` and `purge_interval`, with their defaults.
    pub fn retention(&self) -> crate::purge::Retention {
        let default = crate::purge::Retention::default();
        crate::purge::Retention {
            after: self.purge_after.unwrap_or(default.after),
            interval: self.purge_interval.unwrap_or(default.interval),
        }
    }

    pub fn default_path() -> Result<PathBuf> {
        Ok(endpoint::config_dir()?.join("server.toml"))
    }

    /// Loads the default file, or the defaults when it doesn't exist.
    pub fn load_default() -> Result<Self> {
        let path = Self::default_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        Self::load(&path)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
    }

    pub fn socket_path(&self) -> Result<PathBuf> {
        match self.configured_socket()? {
            Some(path) => Ok(path),
            None => Ok(endpoint::socket_path()?),
        }
    }

    /// `socket` with `~` expanded, when the file sets it.
    pub fn configured_socket(&self) -> Result<Option<PathBuf>> {
        self.socket.as_deref().map(expand_home).transpose()
    }

    pub fn db_path(&self) -> Result<PathBuf> {
        match &self.db {
            Some(path) => expand_home(path),
            None => Ok(endpoint::state_dir()?.join("inbox.redb")),
        }
    }

    /// The TCP bearer token, from `token_file` or the `token_env` variable.
    pub fn token(&self) -> Result<Option<String>> {
        let name = self.token_env.as_deref().unwrap_or(endpoint::TOKEN_ENV);
        read_secret(
            "token_file",
            self.token_file.as_deref(),
            Some(name),
            env_var,
        )
    }

    /// The key that signs `http` deliveries, from `http_secret_file` or the `http_secret_env` variable.
    pub fn http_secret(&self) -> Result<Option<String>> {
        let name = self.http_secret_env.as_deref().unwrap_or(HTTP_SECRET_ENV);
        read_secret(
            "http_secret_file",
            self.http_secret_file.as_deref(),
            Some(name),
            env_var,
        )
    }

    /// `hc`, else `$HC_INBOX_HC`, else `hc` on the `PATH`.
    pub fn hc_program(&self) -> Result<PathBuf> {
        match &self.hc {
            Some(path) => expand_home(path),
            None => Ok(std::env::var_os(HC_ENV)
                .filter(|path| !path.is_empty())
                .map_or_else(|| PathBuf::from("hc"), PathBuf::from)),
        }
    }

    pub fn hc_bot_program(&self) -> Result<PathBuf> {
        match &self.hc_bot {
            Some(path) => expand_home(path),
            None => Ok(PathBuf::from("hc-bot")),
        }
    }

    /// Checks that feed names are unique and each feed is complete.
    pub fn check_feeds(&self) -> Result<()> {
        let mut names = HashSet::new();
        for feed in &self.feeds {
            feed.check()
                .with_context(|| format!("feed {:?}", feed.name))?;
            if !names.insert(feed.name.as_str()) {
                bail!("two feeds are named {:?}", feed.name);
            }
        }
        Ok(())
    }
}

impl FeedConfig {
    pub fn check(&self) -> Result<()> {
        if self.name.is_empty()
            || self
                .name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            bail!("a feed name must be non-empty, without spaces");
        }
        for (key, pointer) in [
            ("title", &self.title),
            ("body", &self.body),
            ("id", &self.id),
        ] {
            if let Some(pointer) = pointer
                && !pointer.is_empty()
                && !pointer.starts_with('/')
            {
                bail!("{key} {pointer:?} is not a JSON pointer: it starts with /");
            }
        }
        for (pointer, template, set) in [
            (
                "title",
                "title_template",
                self.title.is_some() && self.title_template.is_some(),
            ),
            (
                "body",
                "body_template",
                self.body.is_some() && self.body_template.is_some(),
            ),
        ] {
            if set {
                bail!("set {pointer} or {template}, not both");
            }
        }
        let only = |key: &str, set: bool, transport: Transport| {
            if set && self.transport != transport {
                bail!("{key} is only for {transport:?} feeds");
            }
            Ok(())
        };
        only(
            "cursor_field",
            self.cursor_field.is_some(),
            Transport::Ndjson,
        )?;
        only("split", self.split.is_some(), Transport::Raw)?;
        only("ack", self.ack.is_some(), Transport::Websocket)?;
        if self.cursor_field.as_deref() == Some("") {
            bail!("cursor_field is empty");
        }
        Ok(())
    }

    /// The feed's bearer token, from `token_file` or the variable named by `token_env`.
    pub fn token(&self, env: impl Fn(&str) -> Option<String>) -> Result<Option<String>> {
        let token = read_secret(
            "token_file",
            self.token_file.as_deref(),
            self.token_env.as_deref(),
            env,
        )?;
        if token.is_none()
            && let Some(name) = &self.token_env
            && self.token_file.is_none()
        {
            bail!("token_env names {name}, which is unset or empty");
        }
        Ok(token)
    }

    /// `cursor_field` as a JSON pointer.
    pub fn cursor_pointer(&self) -> Option<String> {
        self.cursor_field.as_ref().map(|field| {
            if field.starts_with('/') {
                field.clone()
            } else {
                format!("/{}", field.replace('~', "~0").replace('/', "~1"))
            }
        })
    }
}

/// A duration such as `15m`, `90s`, `30d`, `1w` or `PT1H`, not negative. A day is 24 hours and a week 7 days; months
/// and years, whose length varies, are refused.
fn duration<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<SignedDuration>, D::Error> {
    let text = String::deserialize(deserializer)?;
    let duration = text
        .parse::<Span>()
        .and_then(|span| span.to_duration(SpanRelativeTo::days_are_24_hours()))
        .map_err(|err| serde::de::Error::custom(format!("{text:?} is not a duration: {err}")))?;
    if duration.is_negative() {
        return Err(serde::de::Error::custom(format!("{text:?} is negative")));
    }
    Ok(Some(duration))
}

pub(crate) fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// A trimmed, non-empty secret from `file`, else from the variable `env_name`. `key` names the file's key in errors.
pub(crate) fn read_secret(
    key: &str,
    file: Option<&Path>,
    env_name: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    if let Some(path) = file {
        let path = expand_home(path)?;
        let secret = std::fs::read_to_string(&path)
            .with_context(|| format!("read {key} {}", path.display()))?;
        let secret = secret.trim();
        if secret.is_empty() {
            bail!("{key} {} is empty", path.display());
        }
        return Ok(Some(secret.to_string()));
    }
    Ok(env_name
        .and_then(env)
        .map(|secret| secret.trim().to_string())
        .filter(|secret| !secret.is_empty()))
}

pub(crate) fn expand_home(path: &Path) -> Result<PathBuf> {
    match path.strip_prefix("~") {
        Ok(rest) => Ok(endpoint::home()?.join(rest)),
        Err(_) => Ok(path.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_field() {
        let config: Config = toml::from_str(
            r#"
            socket = "/tmp/hc.sock"
            db = "/tmp/inbox.redb"
            listen = "127.0.0.1:7317"
            token_env = "MY_TOKEN"
            token_file = "/tmp/token"
            "#,
        )
        .unwrap();
        assert_eq!(config.listen, Some("127.0.0.1:7317".parse().unwrap()));
        assert_eq!(config.socket_path().unwrap(), PathBuf::from("/tmp/hc.sock"));
    }

    #[test]
    fn retention_takes_days_and_weeks_and_defaults_to_30_days_weekly() {
        let defaults = Config::default().retention();
        assert_eq!(defaults.after, SignedDuration::from_hours(30 * 24));
        assert_eq!(defaults.interval, SignedDuration::from_hours(7 * 24));

        let config: Config = toml::from_str(
            r#"
            purge_after = "90d"
            purge_interval = "1w"
            "#,
        )
        .unwrap();
        let retention = config.retention();
        assert_eq!(retention.after, SignedDuration::from_hours(90 * 24));
        assert_eq!(retention.interval, SignedDuration::from_hours(7 * 24));

        for refused in [r#"purge_after = "1mo""#, r#"purge_after = "-1d""#] {
            assert!(toml::from_str::<Config>(refused).is_err(), "{refused}");
        }
    }

    fn feeds(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text)?;
        config.check_feeds()?;
        Ok(config)
    }

    #[test]
    fn parses_the_design_example_feed() {
        let config = feeds(
            r#"
            [[feed]]
            name = "github"
            url = "https://hc-inbox-webhook.example.workers.dev/subscribe"
            transport = "websocket"
            token_env = "HC_INBOX_GITHUB_TOKEN"
            title = "/title"
            "#,
        )
        .unwrap();
        let feed = &config.feeds[0];
        assert_eq!(feed.transport, Transport::Websocket);
        assert_eq!(feed.title.as_deref(), Some("/title"));
        let env = |name: &str| (name == "HC_INBOX_GITHUB_TOKEN").then(|| " s3cret\n".to_string());
        assert_eq!(feed.token(env).unwrap().as_deref(), Some("s3cret"));
        assert!(feed.token(|_| None).is_err());
    }

    #[test]
    fn feed_options_must_fit_the_transport() {
        let base = "name = \"f\"\nurl = \"http://127.0.0.1:1\"\n";
        let feed = |extra: &str| feeds(&format!("[[feed]]\n{base}{extra}"));
        assert!(feed("transport = \"ndjson\"\ncursor_field = \"seq\"").is_ok());
        assert!(feed("transport = \"sse\"\ncursor_field = \"seq\"").is_err());
        assert!(feed("transport = \"raw\"\nsplit = \"chunk\"").is_ok());
        assert!(feed("transport = \"ndjson\"\nsplit = \"chunk\"").is_err());
        assert!(feed("transport = \"websocket\"\nack = false").is_ok());
        assert!(feed("transport = \"raw\"\nack = false").is_err());
        assert!(feed("transport = \"raw\"\ntitle = \"title\"").is_err());
        assert!(feed("transport = \"raw\"\ntitle = \"/t\"\ntitle_template = \"{{ t }}\"").is_err());
        assert!(feed("transport = \"raw\"\nbody = \"/b\"\nbody_template = \"{{ b }}\"").is_err());
        assert!(feed("transport = \"raw\"\ntitle_lines = \"join\"").is_ok());
        assert!(feed("transport = \"raw\"\ntitle_lines = \"last\"").is_err());
        assert!(feed("transport = \"carrier-pigeon\"").is_err());
        assert!(
            feeds(&format!(
                "[[feed]]\n{base}transport = \"raw\"\n[[feed]]\n{base}transport = \"sse\""
            ))
            .is_err()
        );
    }

    #[test]
    fn cursor_field_accepts_a_name_or_a_pointer() {
        let config = feeds(
            r#"
            [[feed]]
            name = "a"
            url = "http://127.0.0.1:1"
            transport = "ndjson"
            cursor_field = "a/b"
            [[feed]]
            name = "b"
            url = "http://127.0.0.1:1"
            transport = "ndjson"
            cursor_field = "/meta/seq"
            "#,
        )
        .unwrap();
        assert_eq!(config.feeds[0].cursor_pointer().as_deref(), Some("/a~1b"));
        assert_eq!(
            config.feeds[1].cursor_pointer().as_deref(),
            Some("/meta/seq")
        );
    }

    #[test]
    fn parses_the_design_example_forward_rule_and_delivery_keys() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "k3y\n").unwrap();
        let config: Config = toml::from_str(&format!(
            r#"
            hc = "/opt/bin/hc"
            hc_bot = "/opt/bin/hc-bot"
            http_secret_file = {:?}

            [[forward]]
            name = "triage-webhooks"
            match = {{ source = "feed:*", status = "new" }}
            to = "bot:triage"
            set_status = "triage"
            "#,
            secret.display().to_string()
        ))
        .unwrap();
        assert_eq!(config.forwards[0].when.source.as_deref(), Some("feed:*"));
        assert_eq!(config.hc_program().unwrap(), PathBuf::from("/opt/bin/hc"));
        assert_eq!(
            config.hc_bot_program().unwrap(),
            PathBuf::from("/opt/bin/hc-bot")
        );
        assert_eq!(config.http_secret().unwrap().as_deref(), Some("k3y"));
        assert_eq!(
            Config::default().hc_bot_program().unwrap(),
            PathBuf::from("hc-bot")
        );
    }

    #[test]
    fn rejects_unknown_fields() {
        assert!(toml::from_str::<Config>("listn = \"127.0.0.1:1\"").is_err());
    }

    #[test]
    fn token_file_is_trimmed_and_must_not_be_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "secret\n").unwrap();
        let config = Config {
            token_file: Some(path.clone()),
            ..Default::default()
        };
        assert_eq!(config.token().unwrap().as_deref(), Some("secret"));
        std::fs::write(&path, "\n").unwrap();
        assert!(config.token().is_err());
    }
}
