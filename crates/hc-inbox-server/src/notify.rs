//! Notifications: tells the user, by running a command or through Pushover, that messages are waiting for them.
//!
//! A message waits for the user once it becomes `pending`: published as pending, routed there because no forward rule
//! matched, or moved there by a bot. Once one has waited for [`Timing::after`], each method that matches it sends a
//! notification with the number of messages waiting and the newest of those no earlier notification told of, at most
//! one per [`Timing::interval`]. Notifications are best effort: each is tried once, a failure is logged, and what was
//! told before is not kept across a restart.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::{Message, Status};
use jiff::{SignedDuration, Timestamp};
use minijinja::value::Serde;
use minijinja::{Environment, UndefinedBehavior};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::config::{env_var, expand_home, read_secret};
use crate::forward::{MatchConfig, Matcher};
use crate::store::Store;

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

    /// The template `name` rendered with `vars`, cut to `limit` characters; `None` when there is no such template.
    fn render(&self, name: &str, vars: &Value, limit: usize) -> Result<Option<String>> {
        let Ok(template) = self.templates.get_template(name) else {
            return Ok(None);
        };
        let text = template
            .render(Serde(vars))
            .with_context(|| format!("template {name}"))?;
        Ok(Some(cut(text, limit)))
    }

    async fn send(&self, digest: &Digest) -> Result<()> {
        let vars = variables(digest);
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
                    None => serde_json::to_string(&vars)?,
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
                    .unwrap_or_else(|| cut(default_text(digest), PUSHOVER_MESSAGE));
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
                if let Some(link) = digest
                    .messages
                    .first()
                    .and_then(|message| message.url.as_ref())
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

/// The template variables: `count`, `new` and `messages`, each message without its history.
fn variables(digest: &Digest) -> Value {
    json!({
        "count": digest.count,
        "new": digest.new,
        "messages": digest.messages,
    })
}

/// Pushover's text when the `message` template is unset or renders blank: the count, then a line per listed title.
fn default_text(digest: &Digest) -> String {
    let mut text = match digest.count {
        1 => "1 message waits for you".to_owned(),
        count => format!("{count} messages wait for you"),
    };
    for message in &digest.messages {
        text.push_str("\n- ");
        text.push_str(&message.title);
    }
    let unlisted = digest.new.saturating_sub(digest.messages.len());
    if unlisted > 0 {
        text.push_str(&format!("\n- and {unlisted} more"));
    }
    text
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

/// When notifications go out: a message is notified of once it has been pending for `after`, and each method sends
/// at most one notification per `interval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub after: SignedDuration,
    pub interval: SignedDuration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            after: SignedDuration::from_mins(15),
            interval: SignedDuration::from_mins(5),
        }
    }
}

/// A notification lists at most this many of the messages it is the first to tell of, the most recent first.
pub const LISTED: usize = 3;
/// Events read from the store at once.
const EVENT_BATCH: usize = 256;

/// One notification, as its templates see it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Digest {
    /// The pending messages the method matches.
    count: usize,
    /// The messages that have waited for `after` and that no earlier notification told of.
    new: usize,
    /// The most recent [`LISTED`] of the new ones, the most recent first.
    messages: Vec<Message>,
}

/// A notification to send: its messages are read from the store when it is sent.
#[derive(Debug, PartialEq)]
struct Plan {
    count: usize,
    /// Every message it tells of, the most recent first; the first [`LISTED`] are listed.
    told: Vec<String>,
}

/// How a send went, for the tracker.
#[derive(Debug, PartialEq)]
struct Done {
    index: usize,
    /// When the method was invoked; `None` when it wasn't.
    attempted: Option<Instant>,
    /// The messages the plan told of that this send didn't, because it wasn't made or they changed since: they can
    /// be told of again.
    untold: Vec<String>,
}

/// A pending message, as little of it as deciding needs.
struct Waiting {
    /// When the message became pending.
    since: Timestamp,
    /// Whether each method's `match` meets it.
    matches: Vec<bool>,
}

#[derive(Default)]
struct Sent {
    /// The pending messages a notification of this method has told of.
    told: HashSet<String>,
    last: Option<Instant>,
}

#[derive(Debug, PartialEq)]
enum Next {
    Send(Plan),
    /// Nothing to send now; look again at this time, or after the next change when `None`.
    Wait(Option<Instant>),
}

/// The pending messages, and what each method has told the user of them.
pub(crate) struct Tracker {
    timing: Timing,
    whens: Vec<Matcher>,
    pending: HashMap<String, Waiting>,
    sent: Vec<Sent>,
}

impl Tracker {
    fn new(whens: Vec<Matcher>, timing: Timing) -> Self {
        Self {
            timing,
            sent: whens.iter().map(|_| Sent::default()).collect(),
            whens,
            pending: HashMap::new(),
        }
    }

    /// Records the message as a change at `at` leaves it. A message that becomes pending starts waiting at `at`; one
    /// that stops being pending is forgotten, so it waits afresh if it becomes pending again.
    fn apply(&mut self, message: &Message, at: Timestamp) {
        if message.status == Status::Pending {
            let matches = self
                .whens
                .iter()
                .map(|when| when.matches(message))
                .collect();
            match self.pending.get_mut(&message.id) {
                Some(waiting) => waiting.matches = matches,
                None => {
                    self.pending
                        .insert(message.id.clone(), Waiting { since: at, matches });
                }
            }
        } else if self.pending.remove(&message.id).is_some() {
            for sent in &mut self.sent {
                sent.told.remove(&message.id);
            }
        }
    }

    /// What method `index` does at `now`, which is `clock` on the monotonic clock: a message's wait is measured on
    /// the wall clock, since it may have begun before the server started, and a method's interval on the monotonic
    /// one. The messages a notification tells of are recorded as told; its time is recorded by [`Tracker::finish`].
    fn next(&mut self, index: usize, now: Timestamp, clock: Instant) -> Next {
        let Timing { after, interval } = self.timing;
        let sent = &mut self.sent[index];
        let mut count = 0;
        let mut new: Vec<(Timestamp, &String)> = Vec::new();
        let mut first_due: Option<Timestamp> = None;
        for (id, waiting) in &self.pending {
            if !waiting.matches[index] {
                continue;
            }
            count += 1;
            if sent.told.contains(id) {
                continue;
            }
            let due = waiting
                .since
                .saturating_add(after)
                .unwrap_or(Timestamp::MAX);
            if due <= now {
                new.push((waiting.since, id));
            } else {
                first_due = Some(first_due.map_or(due, |first| first.min(due)));
            }
        }
        if new.is_empty() {
            return Next::Wait(first_due.map(|due| later(clock, now.duration_until(due))));
        }
        if let Some(last) = sent.last {
            let allowed = later(last, interval);
            if allowed > clock {
                return Next::Wait(Some(allowed));
            }
        }
        new.sort_unstable_by(|a, b| b.cmp(a));
        let told: Vec<String> = new.into_iter().map(|(_, id)| id.clone()).collect();
        sent.told.extend(told.iter().cloned());
        Next::Send(Plan { count, told })
    }

    /// Records how a send of method `done.index` went: the interval starts when the method was invoked.
    fn finish(&mut self, done: Done) {
        let sent = &mut self.sent[done.index];
        if let Some(at) = done.attempted {
            sent.last = Some(at);
        }
        for id in &done.untold {
            sent.told.remove(id);
        }
    }
}

/// `duration` after `clock`, or a century after it when that is past what an instant can hold.
fn later(clock: Instant, duration: SignedDuration) -> Instant {
    const FAR: Duration = Duration::from_secs(100 * 365 * 24 * 3600);
    let duration = Duration::try_from(duration).unwrap_or_default();
    clock.checked_add(duration).unwrap_or_else(|| clock + FAR)
}

/// The notifications' starting point: the pending messages and the last event, from one store snapshot.
pub(crate) struct Start {
    seq: u64,
    tracker: Tracker,
}

/// Reads the starting point. The messages already pending wait from their last update, and since what was told
/// before is not kept, those that have waited long enough are told of again.
pub(crate) fn start(notifiers: &[Arc<Notifier>], timing: Timing, store: &Store) -> Result<Start> {
    let whens = notifiers
        .iter()
        .map(|notifier| notifier.when.clone())
        .collect();
    let mut tracker = Tracker::new(whens, timing);
    let seq = store
        .scan_status(Status::Pending, |message| {
            tracker.apply(&message, message.updated)
        })
        .context("read the pending messages")?;
    Ok(Start { seq, tracker })
}

/// Follows the store's changes after `start` and sends each method's notifications, one at a time per method, until
/// `stopped` turns true; then the ones still in progress are dropped. Returns how many it started.
pub(crate) async fn run(
    notifiers: Vec<Arc<Notifier>>,
    start: Start,
    store: Arc<Store>,
    mut stopped: watch::Receiver<bool>,
) -> usize {
    let Start {
        mut seq,
        mut tracker,
    } = start;
    let mut committed = store.subscribe();
    let mut sends = JoinSet::new();
    let mut sending: HashMap<tokio::task::Id, usize> = HashMap::new();
    let mut started = 0;
    'run: loop {
        loop {
            if *stopped.borrow() {
                break 'run;
            }
            let reader = store.clone();
            let after = seq;
            let read = tokio::task::spawn_blocking(move || reader.events_after(after, EVENT_BATCH));
            let batch = tokio::select! {
                read = read => match read {
                    Ok(Ok(batch)) => batch,
                    Ok(Err(err)) => {
                        tracing::error!("notifications stopped: read events: {err}");
                        break 'run;
                    }
                    Err(err) => {
                        tracing::error!("notifications stopped: event task failed: {err}");
                        break 'run;
                    }
                },
                _ = stopped.wait_for(|stop| *stop) => break 'run,
            };
            let caught_up = batch.len() < EVENT_BATCH;
            for event in batch {
                seq = event.seq;
                tracker.apply(&event.message, event.change.at);
            }
            if caught_up {
                break;
            }
        }
        if *stopped.borrow() {
            break;
        }

        let (now, clock) = (Timestamp::now(), Instant::now());
        let mut wake: Option<Instant> = None;
        for (index, notifier) in notifiers.iter().enumerate() {
            if sending.values().any(|busy| *busy == index) {
                continue;
            }
            match tracker.next(index, now, clock) {
                Next::Send(plan) => {
                    let task = sends.spawn(send(index, notifier.clone(), store.clone(), plan));
                    sending.insert(task.id(), index);
                    started += 1;
                }
                Next::Wait(Some(at)) => wake = Some(wake.map_or(at, |wake| wake.min(at))),
                Next::Wait(None) => {}
            }
        }

        let target = seq;
        let sleep = async {
            match wake {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = committed.wait_for(|last| *last > target) => if changed.is_err() { break },
            () = sleep => {}
            Some(done) = sends.join_next_with_id(), if !sends.is_empty() => {
                let (id, done) = match done {
                    Ok((id, done)) => (id, Some(done)),
                    Err(err) => (err.id(), None),
                };
                let index = sending.remove(&id);
                match (done, index) {
                    (Some(done), _) => tracker.finish(done),
                    (None, Some(index)) => tracker.finish(Done {
                        index,
                        attempted: Some(Instant::now()),
                        untold: Vec::new(),
                    }),
                    (None, None) => {}
                }
            }
            _ = stopped.wait_for(|stop| *stop) => break,
        }
    }
    sends.shutdown().await;
    started
}

/// Reads the plan's listed messages and sends the notification, within [`TIMEOUT`]. A listed message that is no
/// longer pending or that the method no longer matches is left out; when none is left, nothing is sent and the plan's
/// messages can be told of again at once. When they can't be read, they can be told of again after the interval.
async fn send(index: usize, notifier: Arc<Notifier>, store: Arc<Store>, plan: Plan) -> Done {
    let name = notifier.name.clone();
    let count = plan.count;
    let mut done = Done {
        index,
        attempted: None,
        untold: Vec::new(),
    };
    let attempt = async {
        let listed: Vec<String> = plan.told.iter().take(LISTED).cloned().collect();
        let read = listed.clone();
        let found = tokio::task::spawn_blocking(move || store.get_many(&read))
            .await?
            .context("read the listed messages")?;
        let mut messages = Vec::new();
        for (id, message) in listed.into_iter().zip(found) {
            match message {
                Some(message)
                    if message.status == Status::Pending && notifier.when.matches(&message) =>
                {
                    messages.push(message)
                }
                _ => done.untold.push(id),
            }
        }
        if messages.is_empty() {
            done.untold = plan.told.clone();
            return Ok(false);
        }
        done.attempted = Some(Instant::now());
        let new = plan.told.len() - done.untold.len();
        notifier
            .send(&Digest {
                count,
                new,
                messages,
            })
            .await
            .map(|()| true)
    };
    match tokio::time::timeout(TIMEOUT, attempt).await {
        Ok(Ok(true)) => tracing::info!(notify = name, count, "notified"),
        Ok(Ok(false)) => {
            tracing::debug!(notify = name, "the listed messages changed: not notifying")
        }
        Ok(Err(err)) => tracing::warn!(notify = name, "notification failed: {err:#}"),
        Err(_) => tracing::warn!(
            notify = name,
            "notification failed: no answer in {TIMEOUT:?}"
        ),
    }
    if done.attempted.is_none() && done.untold.len() < plan.told.len() {
        done.untold = plan.told;
        done.attempted = Some(Instant::now());
    }
    done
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

    fn message(id: &str, status: &str) -> Message {
        serde_json::from_value(json!({
            "id": id, "version": 1, "status": status, "source": "feed:ci", "title": format!("title {id}"),
            "labels": ["ci", "main"], "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap()
    }

    #[test]
    fn templates_render_the_count_and_the_messages() {
        let notifier = notifier(
            "[[notify]]\nname = \"a\"\ncommand = [\"echo\", \"{{ count }} {{ new }} {% for m in messages %}{{ m.source }}: {{ m.title }} {{ m.labels | join(',') }};{% endfor %}{{ missing.deep }}\"]",
        )
        .unwrap();
        let digest = Digest {
            count: 4,
            new: 2,
            messages: vec![message("msg_x", "pending")],
        };
        assert_eq!(
            notifier
                .render("0", &variables(&digest), MAX_COMMAND_TEXT)
                .unwrap()
                .as_deref(),
            Some("4 2 feed:ci: title msg_x ci,main;")
        );
        assert_eq!(
            notifier.render(STDIN, &variables(&digest), 10).unwrap(),
            None
        );
    }

    #[test]
    fn the_default_text_counts_and_lists() {
        let mut digest = Digest {
            count: 1,
            new: 1,
            messages: vec![message("msg_a", "pending")],
        };
        assert_eq!(
            default_text(&digest),
            "1 message waits for you\n- title msg_a"
        );
        digest.count = 7;
        digest.new = 5;
        assert_eq!(
            default_text(&digest),
            "7 messages wait for you\n- title msg_a\n- and 4 more"
        );
    }

    #[test]
    fn long_text_is_cut_to_the_limit_with_an_ellipsis() {
        assert_eq!(cut("abc".into(), 3), "abc");
        assert_eq!(cut("abcd".into(), 3), "ab…");
        assert_eq!(cut("ééééé".into(), 3).chars().count(), 3);
    }

    fn at(minutes: i64) -> Timestamp {
        "2026-01-02T00:00:00Z"
            .parse::<Timestamp>()
            .unwrap()
            .checked_add(SignedDuration::from_mins(minutes))
            .unwrap()
    }

    /// The monotonic clock, `minutes` after `base`.
    fn on(base: Instant, minutes: u64) -> Instant {
        base + Duration::from_secs(minutes * 60)
    }

    fn all() -> Matcher {
        Matcher::new(&MatchConfig::default()).unwrap()
    }

    fn tracker() -> Tracker {
        Tracker::new(vec![all()], Timing::default())
    }

    /// Plans method `index`'s notification at `now` and records it as sent at `clock`.
    fn send_at(
        tracker: &mut Tracker,
        index: usize,
        now: Timestamp,
        clock: Instant,
    ) -> (usize, usize, Vec<String>) {
        let next = tracker.next(index, now, clock);
        let Next::Send(plan) = next else {
            panic!("nothing sent: {next:?}");
        };
        tracker.finish(Done {
            index,
            attempted: Some(clock),
            untold: Vec::new(),
        });
        let listed = plan.told.iter().take(LISTED).cloned().collect();
        (plan.count, plan.told.len(), listed)
    }

    #[test]
    fn a_message_is_told_of_once_it_has_waited_long_enough() {
        let base = Instant::now();
        let mut tracker = tracker();
        assert_eq!(tracker.next(0, at(0), base), Next::Wait(None));
        tracker.apply(&message("msg_a", "pending"), at(0));
        tracker.apply(&message("msg_a", "pending"), at(3));
        assert_eq!(
            tracker.next(0, at(14), on(base, 14)),
            Next::Wait(Some(on(base, 15)))
        );
        assert_eq!(
            send_at(&mut tracker, 0, at(15), on(base, 15)),
            (1, 1, vec!["msg_a".into()])
        );
        assert_eq!(tracker.next(0, at(60), on(base, 60)), Next::Wait(None));
    }

    #[test]
    fn a_message_handled_in_time_is_not_told_of() {
        let base = Instant::now();
        let mut tracker = tracker();
        tracker.apply(&message("msg_a", "pending"), at(0));
        tracker.apply(&message("msg_a", "done"), at(10));
        assert_eq!(tracker.next(0, at(20), on(base, 20)), Next::Wait(None));
    }

    #[test]
    fn notifications_are_throttled_and_list_the_newest_untold() {
        let base = Instant::now();
        let mut tracker = tracker();
        tracker.apply(&message("msg_a", "pending"), at(0));
        tracker.apply(&message("msg_b", "pending"), at(1));
        assert_eq!(
            send_at(&mut tracker, 0, at(15), on(base, 15)),
            (2, 1, vec!["msg_a".into()])
        );
        assert_eq!(
            tracker.next(0, at(16), on(base, 16)),
            Next::Wait(Some(on(base, 20)))
        );
        for (n, id) in ["msg_c", "msg_d", "msg_e", "msg_f"].into_iter().enumerate() {
            tracker.apply(&message(id, "pending"), at(2 + n as i64));
        }
        assert_eq!(
            tracker.next(0, at(19), on(base, 19)),
            Next::Wait(Some(on(base, 20)))
        );
        assert_eq!(
            send_at(&mut tracker, 0, at(20), on(base, 20)),
            (6, 5, vec!["msg_f".into(), "msg_e".into(), "msg_d".into()])
        );
        assert_eq!(tracker.next(0, at(30), on(base, 30)), Next::Wait(None));
    }

    #[test]
    fn the_interval_is_kept_on_the_monotonic_clock() {
        let base = Instant::now();
        let mut tracker = tracker();
        tracker.apply(&message("msg_a", "pending"), at(0));
        tracker.apply(&message("msg_b", "pending"), at(1));
        send_at(&mut tracker, 0, at(15), on(base, 15));
        assert_eq!(
            tracker.next(0, at(60), on(base, 17)),
            Next::Wait(Some(on(base, 20)))
        );
        assert_eq!(
            send_at(&mut tracker, 0, at(63), on(base, 20)),
            (2, 1, vec!["msg_b".into()])
        );
    }

    #[test]
    fn a_message_pending_again_waits_afresh() {
        let base = Instant::now();
        let mut tracker = tracker();
        tracker.apply(&message("msg_a", "pending"), at(0));
        send_at(&mut tracker, 0, at(15), on(base, 15));
        tracker.apply(&message("msg_a", "triage"), at(16));
        tracker.apply(&message("msg_a", "pending"), at(17));
        assert_eq!(
            tracker.next(0, at(20), on(base, 20)),
            Next::Wait(Some(on(base, 32)))
        );
        assert_eq!(
            send_at(&mut tracker, 0, at(32), on(base, 32)),
            (1, 1, vec!["msg_a".into()])
        );
    }

    #[test]
    fn each_method_counts_and_tells_of_the_messages_it_matches() {
        let base = Instant::now();
        let urgent = Matcher::new(&MatchConfig {
            label: Some("urgent".into()),
            ..Default::default()
        })
        .unwrap();
        let mut tracker = Tracker::new(vec![all(), urgent], Timing::default());
        let mut flagged = message("msg_b", "pending");
        tracker.apply(&message("msg_a", "pending"), at(0));
        tracker.apply(&flagged, at(1));
        flagged.labels.push("urgent".into());
        tracker.apply(&flagged, at(2));
        assert_eq!(
            send_at(&mut tracker, 0, at(16), on(base, 16)),
            (2, 2, vec!["msg_b".into(), "msg_a".into()])
        );
        assert_eq!(
            send_at(&mut tracker, 1, at(16), on(base, 16)),
            (1, 1, vec!["msg_b".into()])
        );
    }

    fn store() -> (tempfile::TempDir, Arc<Store>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("inbox.redb")).unwrap();
        (dir, Arc::new(store))
    }

    fn publish(store: &Store, title: &str) -> Message {
        store
            .publish(hc_inbox_proto::PublishRequest {
                title: title.into(),
                ..Default::default()
            })
            .unwrap()
            .0
    }

    fn shell(dir: &Path, script: &str) -> Arc<Notifier> {
        let text = format!(
            "[[notify]]\nname = \"a\"\ncommand = [\"/bin/sh\", \"-c\", {:?}]",
            script.replace("DIR", &dir.display().to_string())
        );
        Arc::new(notifier(&text).unwrap())
    }

    #[test]
    fn changes_after_the_snapshot_wait_from_when_they_became_pending() {
        let (dir, store) = store();
        let before = publish(&store, "before");
        let edited = |message: &Message| {
            store
                .patch(
                    &message.id,
                    message.version,
                    vec![hc_inbox_proto::Op::SetTitle(format!(
                        "{} again",
                        message.title
                    ))],
                )
                .unwrap()
        };
        let before = edited(&before);
        let Start {
            mut seq,
            mut tracker,
        } = start(&[shell(dir.path(), "true")], Timing::default(), &store).unwrap();
        assert_eq!(seq, store.last_seq());
        assert_eq!(tracker.pending[&before.id].since, before.updated);

        let after = publish(&store, "after");
        let after_edited = edited(&after);
        assert!(after_edited.updated > after.created);
        for event in store.events_after(seq, EVENT_BATCH).unwrap() {
            seq = event.seq;
            tracker.apply(&event.message, event.change.at);
        }
        assert_eq!(seq, store.last_seq());
        assert_eq!(tracker.pending[&after.id].since, after.created);
    }

    #[test]
    fn the_interval_starts_when_the_method_is_invoked() {
        let base = Instant::now();
        let mut tracker = tracker();
        tracker.apply(&message("msg_a", "pending"), at(0));
        tracker.apply(&message("msg_b", "pending"), at(1));
        let Next::Send(_) = tracker.next(0, at(15), on(base, 15)) else {
            panic!("nothing planned");
        };
        tracker.finish(Done {
            index: 0,
            attempted: Some(on(base, 17)),
            untold: Vec::new(),
        });
        assert_eq!(
            tracker.next(0, at(20), on(base, 20)),
            Next::Wait(Some(on(base, 22)))
        );
    }

    #[tokio::test]
    async fn a_send_leaves_out_messages_changed_since_it_was_planned() {
        let (dir, store) = store();
        let notifier = Arc::new(
            notifier(&format!(
                "[[notify]]\nname = \"urgent\"\nmatch = {{ label = \"urgent\" }}\ncommand = [\"/bin/sh\", \"-c\", \"cat > {}/out\"]\nstdin = \"{{{{ new }}}}{{% for m in messages %}} {{{{ m.title }}}}{{% endfor %}}\"",
                dir.path().display()
            ))
            .unwrap(),
        );
        let urgent = |title: &str| {
            store
                .publish(hc_inbox_proto::PublishRequest {
                    title: title.into(),
                    labels: vec!["urgent".into()],
                    ..Default::default()
                })
                .unwrap()
                .0
        };
        let (kept, changed) = (urgent("kept"), urgent("changed"));
        let timing = Timing {
            after: SignedDuration::ZERO,
            interval: SignedDuration::ZERO,
        };
        let Start { mut tracker, .. } =
            start(std::slice::from_ref(&notifier), timing, &store).unwrap();
        let Next::Send(plan) = tracker.next(0, Timestamp::now(), Instant::now()) else {
            panic!("nothing planned");
        };
        store
            .patch(
                &changed.id,
                changed.version,
                vec![
                    hc_inbox_proto::Op::RemoveLabel("urgent".into()),
                    hc_inbox_proto::Op::SetTitle("not for this method".into()),
                ],
            )
            .unwrap();
        let before = Instant::now();
        let done = send(0, notifier.clone(), store.clone(), plan).await;
        assert!(done.attempted.is_some_and(|at| at >= before));
        assert_eq!(done.untold, vec![changed.id.clone()]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out")).unwrap(),
            "1 kept"
        );

        std::fs::remove_file(dir.path().join("out")).unwrap();
        store
            .patch(
                &kept.id,
                kept.version,
                vec![hc_inbox_proto::Op::SetStatus(Status::Done)],
            )
            .unwrap();
        let plan = Plan {
            count: 1,
            told: vec![kept.id.clone()],
        };
        let done = send(0, notifier, store, plan).await;
        assert_eq!(
            done,
            Done {
                index: 0,
                attempted: None,
                untold: vec![kept.id.clone()],
            }
        );
        assert!(!dir.path().join("out").exists());
    }

    #[tokio::test]
    async fn nothing_is_sent_once_stopped_even_with_changes_to_catch_up() {
        let (dir, store) = store();
        let notifiers = vec![shell(dir.path(), "true")];
        let timing = Timing {
            after: SignedDuration::ZERO,
            interval: SignedDuration::ZERO,
        };
        let begin = start(&notifiers, timing, &store).unwrap();
        for n in 0..(EVENT_BATCH * 2) {
            publish(&store, &format!("m{n}"));
        }
        let (_stop, stopped) = watch::channel(true);
        let started = tokio::time::timeout(
            Duration::from_secs(5),
            run(notifiers, begin, store, stopped),
        )
        .await
        .unwrap();
        assert_eq!(started, 0);
    }

    #[test]
    fn the_timing_is_configurable() {
        let config: crate::Config =
            toml::from_str("notify_after = \"90s\"\nnotify_interval = \"1h 30m\"").unwrap();
        assert_eq!(
            config.notify_timing(),
            Timing {
                after: SignedDuration::from_secs(90),
                interval: SignedDuration::from_mins(90),
            }
        );
        assert_eq!(crate::Config::default().notify_timing(), Timing::default());
        assert!(toml::from_str::<crate::Config>("notify_after = \"-5m\"").is_err());
        assert!(toml::from_str::<crate::Config>("notify_after = \"soon\"").is_err());
    }
}
