//! The threads that talk to the server and to hc, so the screen never waits on them.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use hc_inbox_proto::client::blocking::Client;
use hc_inbox_proto::{
    Address, AddressKind, AnswerRequest, Counts, Endpoint, Event, EventsQuery, HistoryEvent,
    LinearRequest, ListQuery, Message, Op, PatchRequest, PublishRequest, ReplyRequest, Resolution,
    Status,
};
use serde::Deserialize;

use crate::review::ReviewEvent;

pub(crate) const LOCAL: &str = "local";
const DONE_SHOWN: usize = 200;
const RECONNECT_FIRST: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(30);
const SUBSCRIBED_EVENTS: &str = "created,updated,forwarded,answered,replied,linear,purged";

/// A change to one message, sent with the version it was made against.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Answer(AnswerRequest),
    Patch(PatchRequest),
    /// The user dismisses version `if_version`: an answer with `dismiss`, so whoever waits on the message is told.
    /// A server from before `dismiss` gets the `PATCH` that dismissed until then, which tells nobody.
    Dismiss {
        if_version: u64,
    },
    LinearTrack {
        if_version: u64,
        project: Option<String>,
    },
    LinearUnlink {
        if_version: u64,
    },
    Batch {
        items: Vec<(String, Request)>,
    },
    /// A reply to version `if_version`, then, when `finish` is set, the message finished with
    /// no further answers. Replies take no version, so the message is read first: a newer
    /// version is a conflict, and so is a change between the reply and the finish.
    Reply {
        reply: ReplyRequest,
        if_version: u64,
        finish: bool,
    },
    /// A new message, published done, then forwarded to `to`: the server delivers it to each,
    /// and a bot takes a message the user forwarded as its own to act on. Its outcome comes
    /// back as [`Update::Sent`] with `token`.
    Send {
        token: u64,
        message: Box<PublishRequest>,
        to: Vec<Address>,
        /// The id of the message an earlier try published: only the forward may be left.
        published: Option<String>,
    },
}

/// Why a [`Request::Send`] failed, and what it published before it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendFailed {
    pub error: String,
    pub published: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// The message the request changes; empty for [`Request::Send`].
    pub id: String,
    /// What the change does, for the status line.
    pub label: String,
    pub request: Request,
    /// Given back with the job's result, so the answer form can tell its own answer's.
    pub ticket: Option<u64>,
}

impl Job {
    /// What the app hears of a job that never reached a server.
    pub fn unsent(self, error: String) -> Update {
        match self.request {
            Request::Send { token, .. } => Update::Sent {
                token,
                result: Err(SendFailed {
                    error,
                    published: None,
                }),
            },
            _ => Update::Rejected {
                label: self.label,
                error,
                current: None,
                ticket: self.ticket,
            },
        }
    }
}

/// An hc terminal that a message can be forwarded or sent to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Agent {
    pub address: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default, rename = "where")]
    pub place: Option<String>,
    /// What the agent last reported, such as `idle`; a plain shell reports nothing.
    #[serde(default)]
    pub status: Option<String>,
    /// The hc-bot running in this terminal, named after its folder.
    #[serde(default)]
    pub bot: Option<String>,
}

impl Agent {
    /// The machine hc names in its address (`d7l/t3`), else this one.
    pub(crate) fn machine(&self) -> &str {
        self.address
            .split_once('/')
            .map_or(LOCAL, |(machine, _)| machine)
    }

    /// Whether an agent runs here, one that reports its status or a bot, rather than a shell.
    pub fn is_agent(&self) -> bool {
        self.bot.is_some() || self.status.is_some()
    }

    /// Where the server delivers to it: a bot through hc-bot, which restarts it when needed,
    /// any other agent through its terminal.
    pub fn target(&self) -> Address {
        match &self.bot {
            Some(bot) => Address::new(AddressKind::Bot, bot),
            None => Address {
                kind: AddressKind::Hc,
                address: Some(self.address.clone()),
                name: self.name.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchFailure {
    pub id: String,
    pub error: String,
    pub current: Option<Message>,
}

#[derive(Debug)]
pub enum Update {
    /// Linear availability and configured projects from `/v1/health`.
    LinearConfig {
        available: bool,
        projects: Vec<String>,
    },
    /// Authoritative server counts when list limits truncate what `Connected` loaded.
    Counts(Counts),
    /// Every message the screen shows, after a (re)connect.
    Connected(Vec<Message>),
    Event(Box<Event>),
    Disconnected(String),
    Saved {
        label: String,
        message: Box<Message>,
        /// As [`Job::ticket`].
        ticket: Option<u64>,
    },
    BatchSaved {
        label: String,
        saved: Vec<Message>,
        failed: Vec<BatchFailure>,
    },
    Rejected {
        label: String,
        error: String,
        current: Option<Box<Message>>,
        /// As [`Job::ticket`].
        ticket: Option<u64>,
    },
    Review(ReviewEvent),
    Clipboard(Result<&'static str, String>),
    Terminals(Vec<Agent>),
    TerminalTitles(Vec<(String, Option<String>)>),
    Agents(Result<Vec<Agent>, String>),
    Sent {
        token: u64,
        result: Result<Box<Message>, SendFailed>,
    },
}

/// Runs each job in order until `jobs` closes.
pub fn serve_jobs(endpoint: Endpoint, jobs: Receiver<Job>, updates: Sender<Update>) {
    serve_jobs_with(endpoint, jobs, move |update| updates.send(update).is_ok());
}

pub(crate) fn serve_jobs_with(
    endpoint: Endpoint,
    jobs: Receiver<Job>,
    send_update: impl Fn(Update) -> bool,
) {
    let client = match Client::new(endpoint) {
        Ok(client) => client,
        Err(err) => {
            let _ = send_update(Update::Disconnected(err.to_string()));
            return;
        }
    };
    for job in jobs {
        if let Request::Send {
            token,
            message,
            to,
            published,
        } = job.request
        {
            let result = send(&client, &message, &to, published).map(Box::new);
            if !send_update(Update::Sent { token, result }) {
                return;
            }
            continue;
        }
        if let Request::Batch { items } = job.request {
            let mut saved = Vec::new();
            let mut failed = Vec::new();
            for (id, request) in items {
                let single = Job {
                    id: id.clone(),
                    label: job.label.clone(),
                    request,
                    ticket: None,
                };
                match run_job(&client, &single) {
                    Ok(message) => saved.push(message),
                    Err(err) => failed.push(BatchFailure {
                        id,
                        error: err.to_string(),
                        current: err.current().cloned(),
                    }),
                }
            }
            let batch = Update::BatchSaved {
                label: job.label,
                saved,
                failed,
            };
            if !send_update(batch) {
                return;
            }
            continue;
        }
        let update = match run_job(&client, &job) {
            Ok(message) => Update::Saved {
                label: job.label,
                message: Box::new(message),
                ticket: job.ticket,
            },
            Err(err) => Update::Rejected {
                label: job.label,
                error: err.to_string(),
                current: err.current().cloned().map(Box::new),
                ticket: job.ticket,
            },
        };
        if !send_update(update) {
            return;
        }
    }
}

fn run_job(client: &Client, job: &Job) -> hc_inbox_proto::client::Result<Message> {
    match &job.request {
        Request::Answer(answer) => client.answer(&job.id, answer),
        Request::Patch(patch) => client.patch(&job.id, patch),
        Request::Dismiss { if_version } => {
            let dismissal = AnswerRequest {
                if_version: Some(*if_version),
                answers: Vec::new(),
                done: false,
                dismiss: true,
            };
            match client.answer(&job.id, &dismissal) {
                Err(err) if predates_dismiss(&err) => client.patch(
                    &job.id,
                    &PatchRequest {
                        if_version: *if_version,
                        ops: vec![
                            Op::SetStatus(Status::Done),
                            Op::SetResolution(Resolution::Dismissed),
                        ],
                    },
                ),
                result => result,
            }
        }
        Request::Reply {
            reply,
            if_version,
            finish,
        } => reply_with_version(client, &job.id, reply, *if_version, *finish),
        Request::LinearTrack {
            if_version,
            project,
        } => client.track_linear(
            &job.id,
            &LinearRequest {
                if_version: Some(*if_version),
                project: project.clone(),
            },
        ),
        Request::LinearUnlink { if_version } => client.unlink_linear(
            &job.id,
            &LinearRequest {
                if_version: Some(*if_version),
                project: None,
            },
        ),
        Request::Send { .. } | Request::Batch { .. } => unreachable!("serve_jobs handles these"),
    }
}

fn reply_with_version(
    client: &Client,
    id: &str,
    reply: &ReplyRequest,
    if_version: u64,
    finish: bool,
) -> hc_inbox_proto::client::Result<Message> {
    let current = client.get(id)?;
    if current.version != if_version {
        return Err(conflict(current));
    }
    let replied = client.reply(id, reply)?;
    if !finish {
        return Ok(replied);
    }
    if replied.version != if_version + 1 {
        return Err(conflict(replied));
    }
    client.answer(
        id,
        &AnswerRequest {
            if_version: Some(replied.version),
            answers: Vec::new(),
            done: true,
            dismiss: false,
        },
    )
}

pub fn run_review(
    endpoint: &Endpoint,
    program: &Path,
    review: crate::review::Review,
) -> ReviewEvent {
    let id = review.id.clone();
    let mut version = review.version;
    let mut client: Option<Client> = None;
    crate::review::run(program, review, |action| {
        let client = match &mut client {
            Some(client) => client,
            None => client.insert(Client::new(endpoint.clone()).map_err(|err| {
                crate::review::DeliverError {
                    error: err.to_string(),
                    conflict: None,
                }
            })?),
        };
        deliver_diff_action(client, &id, &mut version, action).map_err(|err| {
            crate::review::DeliverError {
                conflict: err.current().cloned().map(Box::new),
                error: err.to_string(),
            }
        })
    })
}

fn deliver_diff_action(
    client: &Client,
    id: &str,
    version: &mut u64,
    action: crate::review::DiffAction,
) -> hc_inbox_proto::client::Result<Message> {
    let message = match action {
        crate::review::DiffAction::Reply(notes) => reply_with_version(
            client,
            id,
            &ReplyRequest {
                from: None,
                text: Some(notes),
                answers: Vec::new(),
            },
            *version,
            false,
        )?,
        crate::review::DiffAction::Approve { notes: None } => client.answer(
            id,
            &AnswerRequest {
                if_version: Some(*version),
                answers: Vec::new(),
                done: true,
                dismiss: false,
            },
        )?,
        crate::review::DiffAction::Approve { notes: Some(notes) } => reply_with_version(
            client,
            id,
            &ReplyRequest {
                from: None,
                text: Some(notes),
                answers: Vec::new(),
            },
            *version,
            true,
        )?,
    };
    *version = message.version;
    Ok(message)
}

/// Whether `err` is how a server from before `dismiss` refuses a dismissal: it drops the key it doesn't know, and
/// what is left neither answers nor finishes. No other refusal, conflict or lost connection counts.
fn predates_dismiss(err: &hc_inbox_proto::client::Error) -> bool {
    matches!(
        err,
        hc_inbox_proto::client::Error::Api { status: 422, error, .. } if error == "no answers"
    )
}

fn send(
    client: &Client,
    message: &PublishRequest,
    to: &[Address],
    published: Option<String>,
) -> Result<Message, SendFailed> {
    let current = match published {
        Some(id) => client.get(&id).map_err(failed(Some(id)))?,
        None => client.publish(message).map_err(failed(None))?,
    };
    let id = current.id.clone();
    forward(client, current, to).map_err(|error| SendFailed {
        error,
        published: Some(id),
    })
}

fn failed(published: Option<String>) -> impl FnOnce(hc_inbox_proto::client::Error) -> SendFailed {
    move |err| SendFailed {
        error: err.to_string(),
        published,
    }
}

/// Forwards `current` to `to` at the version read, unless its history shows a forward already:
/// a try whose answer was lost. That counts as sent, whatever happened to the message since,
/// such as a recipient closing it, so nothing is delivered twice or undone. A forward that
/// reached only some of `to` is refused rather than sent again over it.
fn forward(client: &Client, current: Message, to: &[Address]) -> Result<Message, String> {
    let reached = forwarded_to(&current);
    let missing: Vec<&Address> = to
        .iter()
        .filter(|address| !reached.iter().any(|r| r.same_target(address)))
        .collect();
    if !reached.is_empty() {
        if missing.is_empty() {
            return Ok(current);
        }
        let missing: Vec<String> = missing.iter().map(ToString::to_string).collect();
        return Err(format!(
            "it was forwarded already, but not to {}; not forwarding it again",
            missing.join(", ")
        ));
    }
    let request = PatchRequest {
        if_version: current.version,
        ops: vec![Op::Forward {
            to: to.to_vec(),
            note: None,
        }],
    };
    client
        .patch(&current.id, &request)
        .map_err(|err| err.to_string())
}

/// Everyone a forward in the message's history added.
fn forwarded_to(message: &Message) -> Vec<&Address> {
    message
        .history
        .iter()
        .filter_map(|entry| match &entry.event {
            HistoryEvent::Updated { ops } => Some(ops),
            _ => None,
        })
        .flatten()
        .filter_map(|op| match op {
            Op::Forward { to, .. } => Some(to),
            _ => None,
        })
        .flatten()
        .collect()
}

fn conflict(current: Message) -> hc_inbox_proto::client::Error {
    hc_inbox_proto::client::Error::Api {
        status: 409,
        error: format!("the message is at version {}", current.version),
        current: Some(Box::new(current.into_summary())),
    }
}

/// Loads the messages and follows the event stream, reconnecting with backoff until the
/// receiver of `updates` is gone.
pub fn follow(endpoint: Endpoint, updates: Sender<Update>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            let _ = updates.send(Update::Disconnected(err.to_string()));
            return;
        }
    };
    runtime.block_on(follow_async(endpoint, move |update| {
        updates.send(update).is_ok()
    }));
}

pub(crate) async fn follow_async(endpoint: Endpoint, send: impl Fn(Update) -> bool) {
    let client = hc_inbox_proto::Client::new(endpoint);
    let mut wait = RECONNECT_FIRST;
    let mut known_linear = (false, Vec::<String>::new());
    loop {
        let reason = match connect(&client).await {
            Ok(Connected {
                counts,
                linear,
                messages,
                mut events,
            }) => {
                wait = RECONNECT_FIRST;
                let truncated = counts.total() as usize > messages.len();
                if !send(Update::Connected(messages)) {
                    return;
                }
                if truncated && !send(Update::Counts(counts)) {
                    return;
                }
                if linear != known_linear {
                    known_linear = linear.clone();
                    let (available, projects) = linear;
                    if !send(Update::LinearConfig {
                        available,
                        projects,
                    }) {
                        return;
                    }
                }
                let mut reason = "the server closed the event stream".to_string();
                while let Some(event) = events.next().await {
                    match event {
                        Ok(event) => {
                            if !send(Update::Event(Box::new(event))) {
                                return;
                            }
                        }
                        Err(err) => {
                            reason = err.to_string();
                            break;
                        }
                    }
                }
                reason
            }
            Err(err) => err.to_string(),
        };
        if !send(Update::Disconnected(reason)) {
            return;
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(RECONNECT_MAX);
    }
}

struct Connected {
    counts: Counts,
    linear: (bool, Vec<String>),
    messages: Vec<Message>,
    events: hc_inbox_proto::client::EventStream,
}

/// The events are asked for after the sequence number read before the lists, so a change made
/// meanwhile arrives as an event even when the lists already have it.
async fn connect(client: &hc_inbox_proto::Client) -> hc_inbox_proto::client::Result<Connected> {
    let health = client.health().await?;
    let seq = health.last_seq;
    let mut messages = Vec::new();
    for status in Status::ALL {
        let limit = if status == Status::Done {
            DONE_SHOWN
        } else {
            1000
        };
        messages.extend(
            client
                .list(&ListQuery {
                    status: Some(status),
                    limit: Some(limit),
                    ..Default::default()
                })
                .await?,
        );
    }
    let events = client
        .events_with(&EventsQuery {
            after: Some(seq),
            events: Some(SUBSCRIBED_EVENTS.into()),
            ..Default::default()
        })
        .await?;
    Ok(Connected {
        counts: health.counts,
        linear: (health.linear, health.linear_projects),
        messages,
        events,
    })
}

pub(crate) fn list_terminals(hc: &Path) -> Vec<Agent> {
    terminals(hc).unwrap_or_default()
}

pub(crate) fn terminal_title(hc: &Path, address: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct Terminal {
        title: Option<String>,
    }
    let output = Command::new(hc)
        .args(["get", "--json", "--", address])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice::<Terminal>(&output.stdout)
        .ok()?
        .title
}

fn terminals(hc: &Path) -> Result<Vec<Agent>, String> {
    let output = Command::new(hc)
        .args(["ls", "--json"])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("cannot run {}: {err}", hc.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("hc ls failed: {}", stderr.trim()));
    }
    parse_agents(&output.stdout)
}

/// Local terminals other than `own`. Without a working hc-bot, bots appear as plain terminals.
pub fn agents(hc: &Path, hc_bot: &Path, own: Option<&str>) -> Result<Vec<Agent>, String> {
    let mut agents = terminals(hc)?;
    agents.retain(|agent| agent.machine() == LOCAL && Some(agent.address.as_str()) != own);
    let bots = Command::new(hc_bot)
        .args(["list", "--json"])
        .env("HC_INBOX_HC", hc)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(output) = bots
        && output.status.success()
    {
        mark_bots(&mut agents, &output.stdout);
    }
    Ok(agents)
}

fn mark_bots(agents: &mut [Agent], json: &[u8]) {
    #[derive(Deserialize)]
    struct Bot {
        name: String,
        terminal: Option<Running>,
    }
    #[derive(Deserialize)]
    struct Running {
        address: String,
    }
    let Ok(bots) = serde_json::from_slice::<Vec<Bot>>(json) else {
        return;
    };
    for bot in bots {
        let Some(running) = bot.terminal else {
            continue;
        };
        if let Some(agent) = agents.iter_mut().find(|a| a.address == running.address) {
            agent.bot = Some(bot.name);
        }
    }
}

pub(crate) enum ClipboardTarget {
    Desktop,
    Terminal,
}

/// Prefer the desktop clipboard locally. Over SSH only the terminal can reach the
/// user's clipboard, and OSC 52 has no acknowledgement.
pub(crate) fn copy_text(text: &str) -> io::Result<ClipboardTarget> {
    use crossterm::clipboard::CopyToClipboard;

    let has = |name| std::env::var_os(name).is_some();
    let desktop = if has("SSH_TTY") || has("SSH_CONNECTION") {
        None
    } else if cfg!(target_os = "macos") {
        Some(("pbcopy", &[][..]))
    } else if cfg!(windows) {
        Some(("clip.exe", &[][..]))
    } else if has("WAYLAND_DISPLAY") {
        Some(("wl-copy", &[][..]))
    } else if has("DISPLAY") {
        Some(("xclip", &["-selection", "clipboard"][..]))
    } else {
        None
    };
    if let Some((program, args)) = desktop {
        match Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let written = child.stdin.take().unwrap().write_all(text.as_bytes());
                let status = child.wait()?;
                written?;
                if !status.success() {
                    return Err(io::Error::other(format!("{program} exited with {status}")));
                }
                return Ok(ClipboardTarget::Desktop);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    crossterm::execute!(
        io::stdout().lock(),
        CopyToClipboard::to_clipboard_from(text)
    )?;
    Ok(ClipboardTarget::Terminal)
}

fn parse_agents(json: &[u8]) -> Result<Vec<Agent>, String> {
    #[derive(Deserialize)]
    struct Listing {
        terminals: Vec<Agent>,
    }
    let listing: Listing =
        serde_json::from_slice(json).map_err(|err| format!("unreadable hc ls output: {err}"))?;
    Ok(listing.terminals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_metadata_comes_from_hc_ls() {
        let json = br#"{"terminals":[
            {"address":"t1","agent":"claude-code","where":"app","status":"idle"},
            {"address":"t2","name":"fix-login"},
            {"address":"t3"}
        ]}"#;
        let agents = parse_agents(json).unwrap();
        assert_eq!(agents[0].agent.as_deref(), Some("claude-code"));
        assert_eq!(agents[0].place.as_deref(), Some("app"));
        assert_eq!(agents[1].name.as_deref(), Some("fix-login"));
        assert!(parse_agents(b"nope").is_err());
    }

    #[test]
    fn running_bots_are_marked_by_their_terminal() {
        let mut agents =
            parse_agents(br#"{"terminals":[{"address":"t1"},{"address":"t2"}]}"#).unwrap();
        mark_bots(
            &mut agents,
            br#"[{"name":"triage","terminal":{"address":"t2","status":"idle"}},
                 {"name":"slack","terminal":null}]"#,
        );
        assert_eq!(agents[0].bot, None);
        assert_eq!(agents[1].bot.as_deref(), Some("triage"));
        assert_eq!(agents[1].target().to_string(), "bot:triage");
        assert_eq!(agents[0].target().to_string(), "hc:t1");
        mark_bots(&mut agents, b"not json");
        assert_eq!(agents[1].bot.as_deref(), Some("triage"));
    }
}
