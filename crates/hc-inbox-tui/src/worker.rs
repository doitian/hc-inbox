//! The threads that talk to the server and to hc, so the screen never waits on them.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use hc_inbox_proto::client::blocking::Client;
use hc_inbox_proto::machine::LOCAL;
use hc_inbox_proto::{
    Address, AddressKind, AnswerRequest, Endpoint, Event, HistoryEvent, ListQuery, Message, Op,
    PatchRequest, PublishRequest, ReplyRequest, Resolution, Status,
};
use serde::Deserialize;

use crate::review::ReviewEvent;

const DONE_SHOWN: usize = 200;
const RECONNECT_FIRST: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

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
    pub fn machine(&self) -> &str {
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

#[derive(Debug)]
pub enum Update {
    /// `update` from the server of `machine`; the others, when not wrapped, are from the first
    /// machine.
    On {
        machine: String,
        update: Box<Update>,
    },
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
    let client = match Client::new(endpoint) {
        Ok(client) => client,
        Err(err) => {
            let _ = updates.send(Update::Disconnected(err.to_string()));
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
            if updates.send(Update::Sent { token, result }).is_err() {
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
        if updates.send(update).is_err() {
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
        } => {
            let current = client.get(&job.id)?;
            if current.version != *if_version {
                return Err(conflict(current));
            }
            let replied = client.reply(&job.id, reply)?;
            if !finish {
                return Ok(replied);
            }
            if replied.version != if_version + 1 {
                return Err(conflict(replied));
            }
            client.answer(
                &job.id,
                &AnswerRequest {
                    if_version: Some(replied.version),
                    answers: Vec::new(),
                    done: true,
                    dismiss: false,
                },
            )
        }
        Request::Send { .. } => unreachable!("serve_jobs sends these"),
    }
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
        ops: to
            .iter()
            .cloned()
            .map(Op::AddSubscriber)
            .chain([Op::SetResolution(Resolution::Forwarded)])
            .collect(),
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
            HistoryEvent::Updated { ops }
                if ops.contains(&Op::SetResolution(Resolution::Forwarded)) =>
            {
                Some(ops)
            }
            _ => None,
        })
        .flatten()
        .filter_map(|op| match op {
            Op::AddSubscriber(address) => Some(address),
            _ => None,
        })
        .collect()
}

fn conflict(current: Message) -> hc_inbox_proto::client::Error {
    hc_inbox_proto::client::Error::Api {
        status: 409,
        error: format!("the message is at version {}", current.version),
        current: Some(Box::new(current.summary())),
    }
}

/// Loads the messages of `machine`'s server and follows its event stream, reconnecting with
/// backoff, until the receiver of `updates` is gone.
pub fn follow(machine: String, endpoint: Endpoint, updates: Sender<Update>) {
    let on = |update: Update| Update::On {
        machine: machine.clone(),
        update: Box::new(update),
    };
    let client = match Client::new(endpoint) {
        Ok(client) => client,
        Err(err) => {
            let _ = updates.send(on(Update::Disconnected(err.to_string())));
            return;
        }
    };
    let mut wait = RECONNECT_FIRST;
    loop {
        let reason = match connect(&client) {
            Ok((messages, events)) => {
                wait = RECONNECT_FIRST;
                if updates.send(on(Update::Connected(messages))).is_err() {
                    return;
                }
                let mut reason = "the server closed the event stream".to_string();
                for event in events {
                    match event {
                        Ok(event) => {
                            if updates.send(on(Update::Event(Box::new(event)))).is_err() {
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
        if updates.send(on(Update::Disconnected(reason))).is_err() {
            return;
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(RECONNECT_MAX);
    }
}

/// The events are asked for after the sequence number read before the lists, so a change made
/// meanwhile arrives as an event even when the lists already have it.
fn connect(
    client: &Client,
) -> hc_inbox_proto::client::Result<(Vec<Message>, hc_inbox_proto::client::blocking::Events)> {
    let seq = client.health()?.last_seq;
    let mut messages = Vec::new();
    for status in Status::ALL {
        let limit = if status == Status::Done {
            DONE_SHOWN
        } else {
            1000
        };
        messages.extend(client.list(&ListQuery {
            status: Some(status),
            limit: Some(limit),
            ..Default::default()
        })?);
    }
    let events = client.events(Some(seq))?;
    Ok((messages, events))
}

pub(crate) fn follow_terminals(hc: &Path, updates: Sender<Update>) {
    let refresh = Duration::from_secs(30);
    while updates
        .send(Update::Terminals(terminals(hc).unwrap_or_default()))
        .is_ok()
    {
        std::thread::sleep(refresh);
    }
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

/// The live terminals in hc on `machines`, from `hc ls --json`, without `own`, each bot among
/// them marked from `hc-bot list --json` run on its machine (through `hc exec` on another).
/// Without a working hc-bot, bots are listed as plain terminals.
pub fn agents(
    hc: &Path,
    hc_bot: &Path,
    own: Option<&str>,
    machines: &[String],
) -> Result<Vec<Agent>, String> {
    let mut agents = terminals(hc)?;
    agents.retain(|agent| {
        Some(agent.address.as_str()) != own
            && machines.iter().any(|machine| machine == agent.machine())
    });
    for machine in machines {
        let mut command = if machine == LOCAL {
            let mut command = Command::new(hc_bot);
            command.args(["list", "--json"]).env("HC_INBOX_HC", hc);
            command
        } else {
            let mut command = Command::new(hc);
            command.args([
                "exec",
                "--on",
                machine,
                "--timeout",
                "30",
                "--",
                "hc-bot",
                "list",
                "--json",
            ]);
            command
        };
        let bots = command.stdin(Stdio::null()).stderr(Stdio::null()).output();
        if let Ok(output) = bots
            && output.status.success()
        {
            let on = (machine != LOCAL).then_some(machine.as_str());
            mark_bots(&mut agents, &output.stdout, on);
        }
    }
    Ok(agents)
}

/// Marks the bots `json` lists; `on` is the machine they run on, when it is not this one, which
/// hc puts in front of its terminals' addresses and the bots get in front of their names.
fn mark_bots(agents: &mut [Agent], json: &[u8], on: Option<&str>) {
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
        let (address, name) = match on {
            Some(machine) => (
                format!("{machine}/{}", running.address),
                format!("{machine}/{}", bot.name),
            ),
            None => (running.address, bot.name),
        };
        if let Some(agent) = agents.iter_mut().find(|a| a.address == address) {
            agent.bot = Some(name);
        }
    }
}

/// Prefer the desktop clipboard locally. Over SSH only the terminal can reach the
/// user's clipboard, and OSC 52 has no acknowledgement.
pub(crate) fn copy_prompt(prompt: &str) -> io::Result<&'static str> {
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
                let written = child.stdin.take().unwrap().write_all(prompt.as_bytes());
                let status = child.wait()?;
                written?;
                if !status.success() {
                    return Err(io::Error::other(format!("{program} exited with {status}")));
                }
                return Ok("Agent prompt copied");
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    crossterm::execute!(
        io::stdout().lock(),
        CopyToClipboard::to_clipboard_from(prompt)
    )?;
    Ok("Agent prompt sent to terminal clipboard (OSC 52)")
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
    fn another_machines_bots_are_named_with_it() {
        let mut agents =
            parse_agents(br#"{"terminals":[{"address":"t2"},{"address":"d7l/t2"}]}"#).unwrap();
        assert_eq!(agents[1].machine(), "d7l");
        mark_bots(
            &mut agents,
            br#"[{"name":"triage","terminal":{"address":"t2"}}]"#,
            Some("d7l"),
        );
        assert_eq!(agents[0].bot, None);
        assert_eq!(agents[1].target().to_string(), "bot:d7l/triage");
    }

    #[test]
    fn running_bots_are_marked_by_their_terminal() {
        let mut agents =
            parse_agents(br#"{"terminals":[{"address":"t1"},{"address":"t2"}]}"#).unwrap();
        mark_bots(
            &mut agents,
            br#"[{"name":"triage","terminal":{"address":"t2","status":"idle"}},
                 {"name":"slack","terminal":null}]"#,
            None,
        );
        assert_eq!(agents[0].bot, None);
        assert_eq!(agents[1].bot.as_deref(), Some("triage"));
        assert_eq!(agents[1].target().to_string(), "bot:triage");
        assert_eq!(agents[0].target().to_string(), "hc:t1");
        mark_bots(&mut agents, b"not json", None);
        assert_eq!(agents[1].bot.as_deref(), Some("triage"));
    }
}
