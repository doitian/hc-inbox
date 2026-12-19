//! Notifications: tells the user, by running a command or through Pushover, that a message is waiting for them.
//!
//! A message waits for the user once it becomes `pending`: published as pending, routed there because no forward rule
//! matched, or moved there by a bot. Notifications are best effort: each method is tried once, a failure is logged,
//! and one that the server had not sent when it stopped is not sent later.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::Message;
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::config::{env_var, expand_home, read_secret};
use crate::forward::{MatchConfig, Matcher};

/// The variable holding the Pushover application token, unless `token_env` names another.
pub const PUSHOVER_TOKEN_ENV: &str = "HC_INBOX_PUSHOVER_TOKEN";
/// The variable holding the Pushover user (or group) key, unless `user_env` names another.
pub const PUSHOVER_USER_ENV: &str = "HC_INBOX_PUSHOVER_USER";
pub const PUSHOVER_API: &str = "https://api.pushover.net/1/messages.json";

/// Pushover's limits, in characters.
const PUSHOVER_TITLE: usize = 250;
const PUSHOVER_MESSAGE: usize = 1024;
const PUSHOVER_URL: usize = 512;
/// A rendered command argument or stdin is cut to this many characters.
const MAX_COMMAND_TEXT: usize = 8 * 1024;
/// How long one notification may take.
const TIMEOUT: Duration = Duration::from_secs(30);

const STDIN: &str = "stdin";
const TITLE: &str = "title";
const MESSAGE: &str = "message";

/// One `[[notify]]` table: a method, `command` or `pushover`, and the messages it is for.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyConfig {
    pub name: String,
    /// Every condition given must hold; none notifies of every message. `status` is not allowed: it is always
    /// `pending`.
    #[serde(default, rename = "match")]
    pub when: MatchConfig,
    /// A program and its arguments, each a template, run without a shell.
    pub command: Option<Vec<String>>,
    /// A template written to the command's stdin. Defaults to the message as JSON.
    pub stdin: Option<String>,
    pub pushover: Option<PushoverConfig>,
}

/// `pushover = { … }`: a notification sent through the Pushover API.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushoverConfig {
    /// A file holding the application token; takes precedence over `token_env`.
    pub token_file: Option<PathBuf>,
    /// The variable holding the application token. Defaults to `HC_INBOX_PUSHOVER_TOKEN`.
    pub token_env: Option<String>,
    /// A file holding the user or group key; takes precedence over `user_env`.
    pub user_file: Option<PathBuf>,
    /// The variable holding the user or group key. Defaults to `HC_INBOX_PUSHOVER_USER`.
    pub user_env: Option<String>,
    /// A template for the notification's title. Defaults to Pushover's, the application's name.
    pub title: Option<String>,
    /// A template for the notification's text. Defaults to the message's title.
    pub message: Option<String>,
    /// -2 (no alert) to 1 (high). Emergency priority (2) is not supported.
    pub priority: Option<i8>,
    pub sound: Option<String>,
    /// The device to notify; all of the user's devices without it.
    pub device: Option<String>,
    /// The API endpoint. Defaults to Pushover's.
    pub api_url: Option<String>,
}

/// A notification method, ready to send.
pub(crate) struct Notifier {
    name: String,
    when: Matcher,
    templates: Environment<'static>,
    method: Method,
}

enum Method {
    Command {
        program: PathBuf,
        args: usize,
    },
    Pushover {
        http: reqwest::Client,
        url: reqwest::Url,
        token: String,
        user: String,
        priority: Option<i8>,
        sound: Option<String>,
        device: Option<String>,
    },
}

/// Builds the notifiers, refusing duplicate names and incomplete methods.
pub(crate) fn notifiers(
    configs: &[NotifyConfig],
    http: &reqwest::Client,
) -> Result<Vec<Arc<Notifier>>> {
    let mut notifiers: Vec<Arc<Notifier>> = Vec::with_capacity(configs.len());
    for config in configs {
        let notifier = Notifier::new(config, http, env_var)
            .with_context(|| format!("notify {:?}", config.name))?;
        if notifiers.iter().any(|other| other.name == notifier.name) {
            bail!("two notify methods are named {:?}", notifier.name);
        }
        notifiers.push(Arc::new(notifier));
    }
    Ok(notifiers)
}

impl Notifier {
    fn new(
        config: &NotifyConfig,
        http: &reqwest::Client,
        env: impl Fn(&str) -> Option<String> + Copy,
    ) -> Result<Self> {
        if config.name.trim().is_empty() {
            bail!("a notify method needs a name");
        }
        if config.when.status.is_some() {
            bail!("match.status is not allowed: a notification is always for a pending message");
        }
        let mut templates = Environment::new();
        templates.set_undefined_behavior(UndefinedBehavior::Chainable);
        let mut add = |name: String, source: &str| {
            templates
                .add_template_owned(name.clone(), source.to_owned())
                .with_context(|| format!("template {name}"))
        };
        let method = match (&config.command, &config.pushover) {
            (Some(command), None) => {
                let Some((program, args)) = command.split_first() else {
                    bail!("command is empty");
                };
                if program.is_empty() {
                    bail!("command names no program");
                }
                for (n, arg) in args.iter().enumerate() {
                    add(n.to_string(), arg)?;
                }
                if let Some(stdin) = &config.stdin {
                    add(STDIN.into(), stdin)?;
                }
                Method::Command {
                    program: expand_home(Path::new(program))?,
                    args: args.len(),
                }
            }
            (None, Some(pushover)) => {
                if config.stdin.is_some() {
                    bail!("stdin is only for a command");
                }
                if let Some(title) = &pushover.title {
                    add(TITLE.into(), title)?;
                }
                if let Some(message) = &pushover.message {
                    add(MESSAGE.into(), message)?;
                }
                if let Some(priority) = pushover.priority
                    && !(-2..=1).contains(&priority)
                {
                    bail!("pushover priority {priority} is not between -2 and 1");
                }
                let url = pushover.api_url.as_deref().unwrap_or(PUSHOVER_API);
                let url = reqwest::Url::parse(url)
                    .ok()
                    .filter(|url| matches!(url.scheme(), "http" | "https"))
                    .with_context(|| format!("pushover api_url {url:?} is not an http(s) URL"))?;
                let secret = |key: &str, file: &Option<PathBuf>, var: &str, env_key: &str| {
                    read_secret(key, file.as_deref(), Some(var), env)?.with_context(|| {
                        format!("pushover needs {key}, or the variable named by {env_key} (default {var})")
                    })
                };
                Method::Pushover {
                    http: http.clone(),
                    url,
                    token: secret(
                        "token_file",
                        &pushover.token_file,
                        pushover.token_env.as_deref().unwrap_or(PUSHOVER_TOKEN_ENV),
                        "token_env",
                    )?,
                    user: secret(
                        "user_file",
                        &pushover.user_file,
                        pushover.user_env.as_deref().unwrap_or(PUSHOVER_USER_ENV),
                        "user_env",
                    )?,
                    priority: pushover.priority,
                    sound: pushover.sound.clone(),
                    device: pushover.device.clone(),
                }
            }
            (None, None) => bail!("set command or pushover"),
            (Some(_), Some(_)) => bail!("set command or pushover, not both"),
        };
        Ok(Self {
            name: config.name.clone(),
            when: Matcher::new(&config.when)?,
            templates,
            method,
        })
    }

    /// The template `name` rendered for `message`, cut to `limit` characters; `None` when there is no such template.
    fn render(&self, name: &str, vars: &Value, limit: usize) -> Result<Option<String>> {
        let Ok(template) = self.templates.get_template(name) else {
            return Ok(None);
        };
        let text = template
            .render(Serde(vars))
            .with_context(|| format!("template {name}"))?;
        Ok(Some(cut(text, limit)))
    }

    async fn send(&self, message: &Message) -> Result<()> {
        let vars = variables(message);
        match &self.method {
            Method::Command { program, args } => {
                let mut command = Command::new(program);
                for n in 0..*args {
                    command.arg(
                        self.render(&n.to_string(), &vars, MAX_COMMAND_TEXT)?
                            .unwrap_or_default(),
                    );
                }
                let stdin = match self.render(STDIN, &vars, MAX_COMMAND_TEXT)? {
                    Some(stdin) => stdin,
                    None => serde_json::to_string(message)?,
                };
                crate::deliver::run(command, Some(&stdin))
                    .await
                    .map_err(|failure| anyhow::anyhow!(failure.error))?;
                Ok(())
            }
            Method::Pushover {
                http,
                url,
                token,
                user,
                priority,
                sound,
                device,
            } => {
                let text = self
                    .render(MESSAGE, &vars, PUSHOVER_MESSAGE)?
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| cut(message.title.clone(), PUSHOVER_MESSAGE));
                let mut form: Vec<(&str, String)> = vec![
                    ("token", token.clone()),
                    ("user", user.clone()),
                    ("message", text),
                ];
                if let Some(title) = self
                    .render(TITLE, &vars, PUSHOVER_TITLE)?
                    .filter(|title| !title.trim().is_empty())
                {
                    form.push(("title", title));
                }
                if let Some(link) = message
                    .url
                    .as_ref()
                    .filter(|link| link.chars().count() <= PUSHOVER_URL)
                {
                    form.push(("url", link.clone()));
                }
                if let Some(priority) = priority {
                    form.push(("priority", priority.to_string()));
                }
                form.extend(sound.clone().map(|sound| ("sound", sound)));
                form.extend(device.clone().map(|device| ("device", device)));
                let response = http
                    .post(url.clone())
                    .header(
                        reqwest::header::CONTENT_TYPE,
                        "application/x-www-form-urlencoded",
                    )
                    .body(serde_urlencoded::to_string(&form)?)
                    .send()
                    .await
                    .context("POST")?;
                let status = response.status();
                if status.is_success() {
                    return Ok(());
                }
                let errors = response
                    .bytes()
                    .await
                    .ok()
                    .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
                    .and_then(|body| body.get("errors").cloned())
                    .and_then(|errors| serde_json::from_value::<Vec<String>>(errors).ok())
                    .map(|errors| format!(": {}", errors.join("; ")))
                    .unwrap_or_default();
                bail!("Pushover answered {status}{errors}")
            }
        }
    }
}

/// The template variables: the message's fields, and the whole message as `message`.
fn variables(message: &Message) -> Value {
    json!({
        "id": message.id,
        "title": message.title,
        "body": message.body,
        "url": message.url,
        "source": message.source,
        "status": message.status.to_string(),
        "labels": message.labels,
        "sender": message.sender.as_ref().map(ToString::to_string),
        "message": message,
    })
}

fn cut(mut text: String, limit: usize) -> String {
    if let Some((at, _)) = text.char_indices().nth(limit) {
        let at = text[..at]
            .char_indices()
            .next_back()
            .map_or(0, |(last, _)| last);
        text.truncate(at);
        text.push('…');
    }
    text
}

/// Whether a change from `old` (none for a new message) to `new` makes the message wait for the user.
pub(crate) fn becomes_pending(old: Option<&Message>, new: &Message) -> bool {
    new.status == hc_inbox_proto::Status::Pending
        && old.is_none_or(|old| old.status != hc_inbox_proto::Status::Pending)
}

/// Messages waiting to be notified of; a message that becomes pending while the queue is full is not notified of.
pub const QUEUE: usize = 64;
/// Notifications in progress at once.
pub const MAX_SENDS: usize = 8;

/// The queue the store hands messages that become pending to, and [`run`] reads.
pub(crate) fn queue() -> (mpsc::Sender<Message>, mpsc::Receiver<Message>) {
    mpsc::channel(QUEUE)
}

/// Sends the notifications for each message `waiting` yields, at most [`MAX_SENDS`] at once, until it closes or
/// `stopped` turns true; then the ones still in progress are dropped.
pub(crate) async fn run(
    notifiers: Vec<Arc<Notifier>>,
    mut waiting: mpsc::Receiver<Message>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut sends = JoinSet::new();
    'messages: loop {
        tokio::select! {
            message = waiting.recv(), if sends.len() < MAX_SENDS => {
                let Some(message) = message else { break };
                let message = Arc::new(message);
                for notifier in notifiers.iter().filter(|notifier| notifier.when.matches(&message)) {
                    while sends.len() >= MAX_SENDS {
                        tokio::select! {
                            _ = sends.join_next() => {}
                            _ = async { let _ = stopped.wait_for(|stop| *stop).await; } => break 'messages,
                        }
                    }
                    sends.spawn(send(notifier.clone(), message.clone()));
                }
            }
            Some(_) = sends.join_next(), if !sends.is_empty() => {}
            _ = async { let _ = stopped.wait_for(|stop| *stop).await; } => break,
        }
    }
    sends.shutdown().await;
}

async fn send(notifier: Arc<Notifier>, message: Arc<Message>) {
    let (id, name) = (&message.id, &notifier.name);
    match tokio::time::timeout(TIMEOUT, notifier.send(&message)).await {
        Ok(Ok(())) => tracing::info!(message = id, notify = name, "notified"),
        Ok(Err(err)) => {
            tracing::warn!(message = id, notify = name, "notification failed: {err:#}")
        }
        Err(_) => tracing::warn!(
            message = id,
            notify = name,
            "notification failed: no answer in {TIMEOUT:?}"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str) -> NotifyConfig {
        #[derive(Deserialize)]
        struct File {
            notify: Vec<NotifyConfig>,
        }
        toml::from_str::<File>(text).unwrap().notify.remove(0)
    }

    fn notifier(text: &str) -> Result<Notifier> {
        let env = |name: &str| match name {
            PUSHOVER_TOKEN_ENV => Some("tok".to_owned()),
            PUSHOVER_USER_ENV => Some("usr".to_owned()),
            _ => None,
        };
        Notifier::new(&config(text), &reqwest::Client::new(), env)
    }

    #[test]
    fn a_method_must_be_complete_and_single() {
        assert!(notifier("[[notify]]\nname = \"a\"\ncommand = [\"true\"]").is_ok());
        assert!(notifier("[[notify]]\nname = \"a\"\npushover = {}").is_ok());
        for bad in [
            "[[notify]]\nname = \"a\"",
            "[[notify]]\nname = \"a\"\ncommand = []",
            "[[notify]]\nname = \"a\"\ncommand = [\"\"]",
            "[[notify]]\nname = \"\"\ncommand = [\"true\"]",
            "[[notify]]\nname = \"a\"\ncommand = [\"true\"]\npushover = {}",
            "[[notify]]\nname = \"a\"\npushover = {}\nstdin = \"x\"",
            "[[notify]]\nname = \"a\"\npushover = { priority = 2 }",
            "[[notify]]\nname = \"a\"\npushover = { user_env = \"NOPE\" }",
            "[[notify]]\nname = \"a\"\npushover = { api_url = \"ftp://x\" }",
            "[[notify]]\nname = \"a\"\ncommand = [\"true\", \"{{ x\"]",
            "[[notify]]\nname = \"a\"\ncommand = [\"true\"]\nmatch = { status = \"pending\" }",
        ] {
            assert!(notifier(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unknown_keys_are_refused() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct File {
            notify: Vec<NotifyConfig>,
        }
        assert!(toml::from_str::<File>("[[notify]]\nname = \"a\"\ncomand = [\"x\"]").is_err());
        assert!(
            toml::from_str::<File>("[[notify]]\nname = \"a\"\npushover = { tokn = \"x\" }")
                .is_err()
        );
    }

    #[test]
    fn secrets_come_from_files_before_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("user"), "from-file\n").unwrap();
        let notifier = notifier(&format!(
            "[[notify]]\nname = \"a\"\npushover = {{ user_file = {:?} }}",
            dir.path().join("user").display().to_string()
        ))
        .unwrap();
        let Method::Pushover { token, user, .. } = &notifier.method else {
            panic!("not pushover");
        };
        assert_eq!((token.as_str(), user.as_str()), ("tok", "from-file"));
    }

    #[test]
    fn templates_render_the_message_fields() {
        let notifier = notifier(
            "[[notify]]\nname = \"a\"\ncommand = [\"echo\", \"{{ source }}: {{ title }} {{ labels | join(',') }} {{ missing.deep }}\"]",
        )
        .unwrap();
        let message: Message = serde_json::from_value(json!({
            "id": "msg_x", "version": 1, "status": "pending", "source": "feed:ci", "title": "Build failed",
            "labels": ["ci", "main"], "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        assert_eq!(
            notifier
                .render("0", &variables(&message), MAX_COMMAND_TEXT)
                .unwrap()
                .as_deref(),
            Some("feed:ci: Build failed ci,main ")
        );
        assert_eq!(
            notifier.render(STDIN, &variables(&message), 10).unwrap(),
            None
        );
    }

    #[test]
    fn long_text_is_cut_to_the_limit_with_an_ellipsis() {
        assert_eq!(cut("abc".into(), 3), "abc");
        assert_eq!(cut("abcd".into(), 3), "ab…");
        assert_eq!(cut("ééééé".into(), 3).chars().count(), 3);
    }

    #[test]
    fn only_a_change_into_pending_notifies() {
        let message = |status: &str| -> Message {
            serde_json::from_value(json!({
                "id": "msg_x", "version": 1, "status": status, "source": "api", "title": "t",
                "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
            }))
            .unwrap()
        };
        assert!(becomes_pending(None, &message("pending")));
        assert!(!becomes_pending(None, &message("triage")));
        assert!(becomes_pending(
            Some(&message("triage")),
            &message("pending")
        ));
        assert!(becomes_pending(Some(&message("done")), &message("pending")));
        assert!(!becomes_pending(
            Some(&message("pending")),
            &message("pending")
        ));
        assert!(!becomes_pending(
            Some(&message("pending")),
            &message("done")
        ));
    }
}
