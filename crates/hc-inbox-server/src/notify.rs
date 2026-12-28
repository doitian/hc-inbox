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
/// Longest sleep before re-checking the wall clock for a pending `notify_after` wait, so a
/// machine sleep cannot delay a due notification indefinitely.
const MAX_WALL_CLOCK_WAIT: Duration = Duration::from_secs(60);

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

/// When notifications go out: a message is notified of once it has been pending for `after`, and at most one
/// notification, of any method, goes out per `interval`.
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
    /// Every message it tells of, the most recent first.
    told: Vec<String>,
    /// The first [`LISTED`] of those, each with the version it was planned at.
    listed: Vec<(String, u64)>,
}

/// How a send went, for the tracker.
#[derive(Debug, PartialEq)]
struct Done {
    index: usize,
    /// When the method was invoked; `None` when it wasn't.
    attempted: Option<Instant>,
    /// The messages the plan told of that this send didn't, because it wasn't made: they can be told of again.
    untold: Vec<String>,
    /// The listed messages that are no longer in the database, purged before the tracker read the change that
    /// finished them: they wait no more.
    gone: Vec<String>,
}

/// A pending message, as little of it as deciding needs.
struct Waiting {
    /// When the message became pending.
    since: Timestamp,
    /// The version the tracker last saw.
    version: u64,
    /// Whether each method's `match` meets it.
    matches: Vec<bool>,
}

#[derive(Default)]
struct Sent {
    /// The pending messages a notification of this method has told of.
    told: HashSet<String>,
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
    /// When the last notification, of any method, was sent.
    last: Option<Instant>,
    /// The method whose turn comes first: the one after the method that sent the last notification.
    turn: usize,
}

impl Tracker {
    fn new(whens: Vec<Matcher>, timing: Timing) -> Self {
        Self {
            timing,
            sent: whens.iter().map(|_| Sent::default()).collect(),
            last: None,
            turn: 0,
            whens,
            pending: HashMap::new(),
        }
    }

    /// Records the message as a change at `at` leaves it. A message that becomes pending starts waiting at `at`; one
    /// that stops being pending or is tracked in Linear is forgotten, so it waits afresh if it returns to the inbox.
    fn apply(&mut self, message: &Message, at: Timestamp) {
        let waiting_in_inbox = message.status == Status::Pending
            && !message.linear.as_ref().is_some_and(|linear| linear.linked);
        if waiting_in_inbox {
            let matches = self
                .whens
                .iter()
                .map(|when| when.matches(message))
                .collect();
            match self.pending.get_mut(&message.id) {
                Some(waiting) => {
                    waiting.version = message.version;
                    waiting.matches = matches;
                }
                None => {
                    self.pending.insert(
                        message.id.clone(),
                        Waiting {
                            since: at,
                            version: message.version,
                            matches,
                        },
                    );
                }
            }
        } else if self.pending.remove(&message.id).is_some() {
            for sent in &mut self.sent {
                sent.told.remove(&message.id);
            }
        }
    }

    /// What method `index` does at `now`, which is `clock` on the monotonic clock: a message's wait is measured on
    /// the wall clock, since it may have begun before the server started, and the interval, shared by all methods, on
    /// the monotonic one. The messages a notification tells of are recorded as told; its time is recorded by [`Tracker::finish`].
    fn next(&mut self, index: usize, now: Timestamp, clock: Instant) -> Next {
        let Timing { after, interval } = self.timing;
        let sent = &mut self.sent[index];
        let mut count = 0;
        let mut new: Vec<(Timestamp, &String, u64)> = Vec::new();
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
                new.push((waiting.since, id, waiting.version));
            } else {
                first_due = Some(first_due.map_or(due, |first| first.min(due)));
            }
        }
        if new.is_empty() {
            return Next::Wait(first_due.map(|due| later(clock, now.duration_until(due))));
        }
        if let Some(last) = self.last {
            let allowed = later(last, interval);
            if allowed > clock {
                return Next::Wait(Some(allowed));
            }
        }
        new.sort_unstable_by(|a, b| b.cmp(a));
        sent.told.extend(new.iter().map(|(_, id, _)| (*id).clone()));
        Next::Send(Plan {
            count,
            listed: new
                .iter()
                .take(LISTED)
                .map(|(_, id, version)| ((*id).clone(), *version))
                .collect(),
            told: new.into_iter().map(|(_, id, _)| id.clone()).collect(),
        })
    }

    /// The first method, in turn, with a notification to send, and its plan; or when to look again. Methods take
    /// turns: the one after the method that sent the last notification goes first, wrapping in table order, so one
    /// that always has something new can't keep the others waiting.
    fn pick(&mut self, now: Timestamp, clock: Instant) -> Option<Result<(usize, Plan), Instant>> {
        let (methods, turn) = (self.sent.len(), self.turn);
        let mut wake: Option<Instant> = None;
        for index in (0..methods).map(|n| (turn + n) % methods) {
            match self.next(index, now, clock) {
                Next::Send(plan) => return Some(Ok((index, plan))),
                Next::Wait(Some(at)) => wake = Some(wake.map_or(at, |wake| wake.min(at))),
                Next::Wait(None) => {}
            }
        }
        wake.map(Err)
    }

    /// Records how a send of method `done.index` went: the interval, for every method, starts when it was invoked.
    fn finish(&mut self, done: Done) {
        if let Some(at) = done.attempted {
            self.last = Some(at);
            self.turn = (done.index + 1) % self.sent.len();
        }
        let sent = &mut self.sent[done.index];
        for id in &done.untold {
            sent.told.remove(id);
        }
        for id in &done.gone {
            self.forget(id);
        }
    }

    fn forget(&mut self, id: &str) {
        if self.pending.remove(id).is_some() {
            for sent in &mut self.sent {
                sent.told.remove(id);
            }
        }
    }

    /// Caps wall-clock `notify_after` waits to `max_wait` without waking before the shared
    /// monotonic interval ends.
    fn sleep_deadline(&self, wake: Instant, clock: Instant, max_wait: Duration) -> Instant {
        let interval_end = self
            .last
            .map(|last| later(last, self.timing.interval))
            .filter(|&end| end > clock);
        let earliest = interval_end.map_or(wake, |end| wake.max(end));
        let cap = clock
            .checked_add(max_wait)
            .map_or(earliest, |cap| interval_end.map_or(cap, |end| cap.max(end)));
        earliest.min(cap)
    }
}

/// Reads at most a batch of the events after `seq` into the tracker and returns whether it caught up. Only a purge
/// removes events, so a gap in their sequence numbers means some of the tracked messages may have been finished and
/// purged with the events that told so: the tracker then forgets every tracked message that is gone.
fn follow(store: &Store, seq: &mut u64, tracker: &mut Tracker) -> crate::store::Result<bool> {
    let (batch, newest) = store.events_since_without_payload(*seq, EVENT_BATCH)?;
    let caught_up = batch.len() < EVENT_BATCH;
    let mut gap = false;
    for event in batch {
        gap |= event.seq != *seq + 1;
        *seq = event.seq;
        match &event.body {
            hc_inbox_proto::EventBody::Message {
                change, message, ..
            } => tracker.apply(message, change.at),
            hc_inbox_proto::EventBody::Purged { ids, .. } => {
                for id in ids {
                    tracker.forget(id);
                }
            }
        }
    }
    if caught_up && newest > *seq {
        gap = true;
        *seq = newest;
    }
    if gap {
        let ids: Vec<String> = tracker.pending.keys().cloned().collect();
        for (id, message) in ids.iter().zip(store.get_many(&ids)?) {
            if message.is_none() {
                tracker.forget(id);
            }
        }
    }
    Ok(caught_up)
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

/// Follows the store's changes after `start` and sends the methods' notifications, one at a time, until `stopped`
/// turns true; then the ones still in progress are dropped. Returns how many it started.
pub(crate) async fn run(
    notifiers: Vec<Arc<Notifier>>,
    start: Start,
    store: Arc<Store>,
    stopped: watch::Receiver<bool>,
) -> usize {
    run_with(
        notifiers,
        start,
        store,
        stopped,
        Timestamp::now,
        MAX_WALL_CLOCK_WAIT,
    )
    .await
}

async fn run_with(
    notifiers: Vec<Arc<Notifier>>,
    start: Start,
    store: Arc<Store>,
    mut stopped: watch::Receiver<bool>,
    now_fn: fn() -> Timestamp,
    max_wall_clock_wait: Duration,
) -> usize {
    let Start {
        mut seq,
        mut tracker,
    } = start;
    let mut committed = store.subscribe();
    let mut sends = JoinSet::new();
    let mut sending: HashMap<tokio::task::Id, usize> = HashMap::new();
    let mut started = 0;
    let mut force_follow = false;
    'run: loop {
        while force_follow || committed.borrow().last_seq > seq {
            force_follow = false;
            if *stopped.borrow() {
                break 'run;
            }
            let reader = store.clone();
            let read = tokio::task::spawn_blocking(move || {
                let caught_up = follow(&reader, &mut seq, &mut tracker);
                (seq, tracker, caught_up)
            });
            let caught_up;
            (seq, tracker, caught_up) = tokio::select! {
                read = read => match read {
                    Ok(read) => read,
                    Err(err) => {
                        tracing::error!("notifications stopped: event task failed: {err}");
                        break 'run;
                    }
                },
                _ = stopped.wait_for(|stop| *stop) => break 'run,
            };
            match caught_up {
                Ok(true) => {}
                Ok(false) => force_follow = true,
                Err(err) => {
                    tracing::error!("notifications stopped: read events: {err}");
                    break 'run;
                }
            }
        }
        if *stopped.borrow() {
            break;
        }

        let (now, clock) = (now_fn(), Instant::now());
        let mut wake: Option<Instant> = None;
        if sending.is_empty() {
            match tracker.pick(now, clock) {
                Some(Ok((index, plan))) => {
                    let task =
                        sends.spawn(send(index, notifiers[index].clone(), store.clone(), plan));
                    sending.insert(task.id(), index);
                    started += 1;
                }
                Some(Err(at)) => {
                    wake = Some(tracker.sleep_deadline(at, clock, max_wall_clock_wait));
                }
                None => {}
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
            changed = committed.wait_for(|state| state.last_seq > target) => if changed.is_err() { break },
            () = sleep => {}
            Some(done) = sends.join_next_with_id(), if !sends.is_empty() => {
                let (id, done) = match done {
                    Ok((id, done)) => (id, Some(done)),
                    Err(err) => (err.id(), None),
                };
                let index = sending.remove(&id);
                match (done, index) {
                    (Some(done), _) => {
                        if done.attempted.is_none() {
                            force_follow = true;
                        }
                        tracker.finish(done);
                    }
                    (None, Some(index)) => tracker.finish(Done {
                        index,
                        attempted: Some(Instant::now()),
                        untold: Vec::new(),
                        gone: Vec::new(),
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

/// Reads the plan's listed messages and sends the notification, within [`TIMEOUT`]. It is sent only when every listed
/// message is still at the version it was planned at; otherwise something changed since (an edit, a move out of
/// `pending` and back), so nothing is sent and the plan's messages are left for the next plan, made from the changes
/// since. When the messages can't be read, they can be told of again after the interval.
async fn send(index: usize, notifier: Arc<Notifier>, store: Arc<Store>, plan: Plan) -> Done {
    let name = notifier.name.clone();
    let count = plan.count;
    let mut done = Done {
        index,
        attempted: None,
        untold: Vec::new(),
        gone: Vec::new(),
    };
    let attempt = async {
        let ids: Vec<String> = plan.listed.iter().map(|(id, _)| id.clone()).collect();
        let found = tokio::task::spawn_blocking(move || store.get_many(&ids))
            .await?
            .context("read the listed messages")?;
        let unchanged = found.len() == plan.listed.len()
            && found
                .iter()
                .zip(&plan.listed)
                .all(|(message, (_, version))| {
                    message
                        .as_ref()
                        .is_some_and(|message| message.version == *version)
                });
        if !unchanged {
            done.untold = plan.told.clone();
            done.gone = plan
                .listed
                .iter()
                .zip(&found)
                .filter(|(_, message)| message.is_none())
                .map(|((id, _), _)| id.clone())
                .collect();
            return Ok(false);
        }
        done.attempted = Some(Instant::now());
        notifier
            .send(&Digest {
                count,
                new: plan.told.len(),
                messages: found.into_iter().flatten().collect(),
            })
            .await
            .map(|()| true)
    };
    match tokio::time::timeout(TIMEOUT, attempt).await {
        Ok(Ok(true)) => tracing::info!(notify = name, count, "notified"),
        Ok(Ok(false)) => {
            tracing::debug!(notify = name, "the listed messages changed: planning again")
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
            gone: Vec::new(),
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
    fn each_method_tells_of_what_it_matches_and_all_share_one_interval() {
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
            tracker.next(1, at(16), on(base, 16)),
            Next::Wait(Some(on(base, 21)))
        );
        assert_eq!(
            send_at(&mut tracker, 1, at(21), on(base, 21)),
            (1, 1, vec!["msg_b".into()])
        );
    }

    #[test]
    fn methods_take_turns_even_when_the_first_always_has_more() {
        let base = Instant::now();
        let urgent = Matcher::new(&MatchConfig {
            label: Some("urgent".into()),
            ..Default::default()
        })
        .unwrap();
        let mut tracker = Tracker::new(vec![all(), urgent], Timing::default());
        let mut flagged = message("msg_a", "pending");
        flagged.labels.push("urgent".into());
        tracker.apply(&flagged, at(0));
        let pick = |tracker: &mut Tracker, minute: u64| {
            let Some(Ok((index, plan))) = tracker.pick(at(minute as i64), on(base, minute)) else {
                panic!("nothing picked at {minute}");
            };
            tracker.finish(Done {
                index,
                attempted: Some(on(base, minute)),
                untold: Vec::new(),
                gone: Vec::new(),
            });
            (index, plan.told)
        };
        assert_eq!(pick(&mut tracker, 15), (0, vec!["msg_a".to_owned()]));
        tracker.apply(&message("msg_b", "pending"), at(1));
        tracker.apply(&message("msg_c", "pending"), at(2));
        assert_eq!(tracker.pick(at(19), on(base, 19)), Some(Err(on(base, 20))));
        assert_eq!(pick(&mut tracker, 20), (1, vec!["msg_a".to_owned()]));
        assert_eq!(
            pick(&mut tracker, 25),
            (0, vec!["msg_c".to_owned(), "msg_b".to_owned()])
        );
        assert_eq!(tracker.pick(at(30), on(base, 30)), None);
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
            if let hc_inbox_proto::EventBody::Message {
                change, message, ..
            } = &event.body
            {
                tracker.apply(message, change.at);
            }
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
            gone: Vec::new(),
        });
        assert_eq!(
            tracker.next(0, at(20), on(base, 20)),
            Next::Wait(Some(on(base, 22)))
        );
    }

    /// A store, a method for `urgent` messages that writes `new` and the listed titles to `DIR/out`, and a tracker
    /// for it started on the store, sending at once.
    #[cfg(unix)]
    fn urgent_method() -> (tempfile::TempDir, Arc<Store>, Arc<Notifier>) {
        let (dir, store) = store();
        let notifier = Arc::new(
            notifier(&format!(
                "[[notify]]\nname = \"urgent\"\nmatch = {{ label = \"urgent\" }}\ncommand = [\"/bin/sh\", \"-c\", \"cat > {}/out\"]\nstdin = \"{{{{ new }}}}{{% for m in messages %}} {{{{ m.title }}}}{{% endfor %}}\"",
                dir.path().display()
            ))
            .unwrap(),
        );
        (dir, store, notifier)
    }

    #[cfg(unix)]
    fn urgent(store: &Store, title: &str) -> Message {
        store
            .publish(hc_inbox_proto::PublishRequest {
                title: title.into(),
                labels: vec!["urgent".into()],
                ..Default::default()
            })
            .unwrap()
            .0
    }

    #[cfg(unix)]
    fn patch(store: &Store, id: &str, ops: Vec<hc_inbox_proto::Op>) {
        let version = store.get(id).unwrap().version;
        store.patch(id, version, ops).unwrap();
    }

    #[cfg(unix)]
    fn at_once() -> Timing {
        Timing {
            after: SignedDuration::ZERO,
            interval: SignedDuration::ZERO,
        }
    }

    #[cfg(unix)]
    fn catch_up(store: &Store, seq: &mut u64, tracker: &mut Tracker) {
        while !follow(store, seq, tracker).unwrap() {}
    }

    #[cfg(unix)]
    fn plan(tracker: &mut Tracker) -> Plan {
        match tracker.next(0, Timestamp::now(), Instant::now()) {
            Next::Send(plan) => plan,
            next => panic!("nothing planned: {next:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_message_changed_since_the_plan_makes_it_plan_again() {
        let (dir, store, notifier) = urgent_method();
        let (kept, changed) = (urgent(&store, "kept"), urgent(&store, "changed"));
        let Start {
            mut seq,
            mut tracker,
        } = start(std::slice::from_ref(&notifier), at_once(), &store).unwrap();
        let first = plan(&mut tracker);
        patch(
            &store,
            &changed.id,
            vec![
                hc_inbox_proto::Op::RemoveLabel("urgent".into()),
                hc_inbox_proto::Op::SetTitle("not for this method".into()),
            ],
        );
        let done = send(0, notifier.clone(), store.clone(), first).await;
        assert_eq!(
            done,
            Done {
                index: 0,
                attempted: None,
                untold: vec![changed.id.clone(), kept.id.clone()],
                gone: Vec::new(),
            }
        );
        assert!(!dir.path().join("out").exists());

        tracker.finish(done);
        catch_up(&store, &mut seq, &mut tracker);
        let second = plan(&mut tracker);
        assert_eq!(second.told, vec![kept.id.clone()]);
        let before = Instant::now();
        let done = send(0, notifier, store, second).await;
        assert!(done.attempted.is_some_and(|at| at >= before));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out")).unwrap(),
            "1 kept"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_message_handled_and_pending_again_since_the_plan_waits_afresh() {
        let (dir, store, notifier) = urgent_method();
        let message = urgent(&store, "again");
        let timing = Timing {
            after: SignedDuration::from_mins(15),
            interval: SignedDuration::ZERO,
        };
        let Start {
            mut seq,
            mut tracker,
        } = start(std::slice::from_ref(&notifier), timing, &store).unwrap();
        let later = Timestamp::now()
            .checked_add(SignedDuration::from_mins(16))
            .unwrap();
        let Next::Send(planned) = tracker.next(0, later, Instant::now()) else {
            panic!("nothing planned");
        };
        patch(
            &store,
            &message.id,
            vec![hc_inbox_proto::Op::SetStatus(Status::Done)],
        );
        patch(
            &store,
            &message.id,
            vec![hc_inbox_proto::Op::SetStatus(Status::Pending)],
        );
        let done = send(0, notifier, store.clone(), planned).await;
        assert_eq!(done.attempted, None);
        assert!(!dir.path().join("out").exists());

        tracker.finish(done);
        catch_up(&store, &mut seq, &mut tracker);
        let Next::Wait(Some(_)) = tracker.next(0, Timestamp::now(), Instant::now()) else {
            panic!("the new wait has not elapsed");
        };
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_message_purged_before_the_tracker_saw_it_finish_waits_no_more() {
        let (dir, store, notifier) = urgent_method();
        let (kept, purged) = (urgent(&store, "kept"), urgent(&store, "purged"));
        let Start {
            mut seq,
            mut tracker,
        } = start(std::slice::from_ref(&notifier), at_once(), &store).unwrap();
        let first = plan(&mut tracker);
        patch(
            &store,
            &purged.id,
            vec![hc_inbox_proto::Op::SetStatus(Status::Done)],
        );
        store.purge(Timestamp::MAX).unwrap();
        let done = send(0, notifier.clone(), store.clone(), first).await;
        assert_eq!(done.attempted, None);
        assert_eq!(done.gone, vec![purged.id.clone()]);

        tracker.finish(done);
        catch_up(&store, &mut seq, &mut tracker);
        let second = plan(&mut tracker);
        assert_eq!(second.told, vec![kept.id.clone()]);
        let done = send(0, notifier, store, second).await;
        assert!(done.attempted.is_some());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out")).unwrap(),
            "1 kept"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_told_message_purged_before_the_tracker_saw_it_finish_leaves_the_count() {
        let (dir, store, notifier) = urgent_method();
        let told = urgent(&store, "told");
        let Start {
            mut seq,
            mut tracker,
        } = start(std::slice::from_ref(&notifier), at_once(), &store).unwrap();
        let first = plan(&mut tracker);
        let done = send(0, notifier.clone(), store.clone(), first).await;
        assert!(done.attempted.is_some());
        tracker.finish(done);

        let waiting = urgent(&store, "waiting");
        catch_up(&store, &mut seq, &mut tracker);
        patch(
            &store,
            &told.id,
            vec![hc_inbox_proto::Op::SetStatus(Status::Done)],
        );
        store.purge(Timestamp::MAX).unwrap();
        catch_up(&store, &mut seq, &mut tracker);
        let second = plan(&mut tracker);
        assert_eq!((second.count, &second.told), (1, &vec![waiting.id.clone()]));
        send(0, notifier, store, second).await;
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out")).unwrap(),
            "1 waiting"
        );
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

    #[test]
    fn wall_clock_waits_are_capped_without_shortening_monotonic_intervals() {
        let base = Instant::now();
        let max_wait = Duration::from_secs(60);
        let mut tracker = tracker();

        assert_eq!(
            tracker.sleep_deadline(base + Duration::from_secs(15 * 60), base, max_wait),
            base + max_wait
        );
        assert_eq!(
            tracker.sleep_deadline(base + Duration::from_secs(10), base, max_wait),
            base + Duration::from_secs(10)
        );

        tracker.last = Some(base);
        let interval_end = base + Duration::from_secs(5 * 60);
        assert_eq!(
            tracker.sleep_deadline(interval_end, base, max_wait),
            interval_end,
            "monotonic interval waits are not woken early"
        );
        assert_eq!(
            tracker.sleep_deadline(base + Duration::from_secs(2 * 60), base, max_wait),
            interval_end,
            "wall-clock waits before interval end wait until the interval ends"
        );
        assert_eq!(
            tracker.sleep_deadline(base + Duration::from_secs(15 * 60), base, max_wait),
            interval_end,
            "wall-clock waits past interval end wake once the interval ends"
        );
        assert_eq!(
            tracker.sleep_deadline(
                interval_end + Duration::from_secs(10 * 60),
                interval_end,
                max_wait
            ),
            interval_end + max_wait,
            "once the interval has elapsed, long wall-clock waits are capped"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn notification_loop_skips_redundant_reads_and_recovers_after_clock_jump() {
        use std::sync::atomic::{AtomicI64, Ordering};

        static CLOCK_SECS: AtomicI64 = AtomicI64::new(0);
        fn fake_now() -> Timestamp {
            Timestamp::from_second(CLOCK_SECS.load(Ordering::SeqCst)).unwrap()
        }

        let (dir, store) = store();
        let initial = publish(&store, "before sleep");
        CLOCK_SECS.store(initial.updated.as_second(), Ordering::SeqCst);

        let notifiers = vec![shell(dir.path(), "cat >> DIR/out; printf '\\n' >> DIR/out")];
        let timing = Timing {
            after: SignedDuration::from_mins(15),
            interval: SignedDuration::ZERO,
        };
        let begin = start(&notifiers, timing, &store).unwrap();
        assert_eq!(store.events_reads(), 0);

        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(run_with(
            notifiers,
            begin,
            store.clone(),
            stopped,
            fake_now,
            Duration::from_millis(40),
        ));

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!dir.path().join("out").exists());
        assert_eq!(
            store.events_reads(),
            0,
            "startup and wall-clock recheck timers must not read the events table"
        );

        // Simulate waking from a 20-minute sleep where monotonic time barely moved.
        CLOCK_SECS.fetch_add(20 * 60, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dir.path().join("out").exists() {
            assert!(Instant::now() < deadline, "timed out waiting for recovery");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            store.events_reads(),
            0,
            "completing a send without new commits must not read the events table"
        );

        publish(&store, "after wake");
        CLOCK_SECS.fetch_add(20 * 60, Ordering::SeqCst);
        let lines = || {
            std::fs::read_to_string(dir.path().join("out"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while lines() < 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for second notification"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(store.events_reads(), 1);

        stop.send_replace(true);
        let started = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(started, 2);
    }
}
