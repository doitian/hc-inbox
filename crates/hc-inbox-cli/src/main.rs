mod args;
mod render;
mod triage;
mod update;
mod watch;

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{ArgGroup, ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use hc_inbox_proto::client::blocking::Client;
use hc_inbox_proto::{
    Address, AddressKind, AnswerRequest, EventName, HealthQuery, LinearRequest, ListQuery, Message,
    Op, Payload, PublishRequest, ReplyRequest, Resolution, Status,
};
use jiff::{Span, SpanRelativeTo};

use crate::args::{AnswerFlags, Context, QuestionDetails, ReviewFlags};

const SKILL: &str = include_str!("../SKILL.md");

const ENVIRONMENT: &str = "\
Environment:
  HC_INBOX_SOCKET  the server's Unix socket (default: $XDG_RUNTIME_DIR/hc-inbox/server.sock,
                   or ~/Library/Caches/hc-inbox/server.sock on macOS), or on Windows its named
                   pipe (default: \\\\.\\pipe\\hc-inbox-%USERNAME%)
  HC_INBOX_URL     use the server's TCP listener instead, as http://host:port
  HC_INBOX_TOKEN   the bearer token for HC_INBOX_URL
  HC_TERMINAL_ID   this agent's hc terminal: the default sender of publish and reply";

/// Publish, read, update and answer hc-inbox messages.
#[derive(Debug, Parser)]
#[command(
    name = "hc-inbox-cli",
    version,
    about,
    after_help = ENVIRONMENT,
    arg_required_else_help = true
)]
struct Cli {
    /// Print the SKILL.md that teaches an agent how to use the inbox
    #[arg(long)]
    skill: bool,
    /// Print JSON instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Publish a message; prints its id
    Publish(PublishArgs),
    /// List messages, the most recently updated first
    List(ListArgs),
    /// Print the exact number of messages in a status or waiting for the person, optionally long-polling
    Count(CountArgs),
    /// Show a message with its history
    Show {
        id: String,
        #[command(flatten)]
        format: MarkdownFlag,
    },
    /// Change a message; each flag is one operation, applied in order and all together
    Update(UpdateArgs),
    /// Forward a message to its recipients without changing its status
    Forward(ForwardArgs),
    /// Answer a message's questions
    Answer(AnswerArgs),
    /// Add a reply to a message's thread
    Reply(ReplyArgs),
    /// Triage a message in Linear, or unlink its Linear issue
    Linear(LinearArgs),
    /// Print changes as they happen, one JSON event per line
    Watch(WatchArgs),
    /// Work through the messages waiting in triage: show the oldest, then act on it
    #[command(after_help = triage::HELP)]
    Triage(TriageArgs),
}

#[derive(Debug, Args)]
struct TriageArgs {
    /// Only messages addressed to this subscriber, such as bot:triage
    #[arg(long, value_name = "ADDRESS")]
    subscriber: Option<Address>,
}

#[derive(Debug, Args)]
struct BodyFlags {
    /// The body, in Markdown; - reads it from stdin
    #[arg(long, value_name = "TEXT", conflicts_with = "file")]
    body: Option<String>,
    /// Read the body from this file
    #[arg(long, value_name = "FILE")]
    file: Option<PathBuf>,
}

impl BodyFlags {
    fn read(&self) -> Result<Option<String>> {
        match (&self.body, &self.file) {
            (Some(body), _) => text_or_stdin(body).map(Some),
            (None, Some(file)) => std::fs::read_to_string(file)
                .with_context(|| format!("read {}", file.display()))
                .map(Some),
            (None, None) => Ok(None),
        }
    }
}

#[derive(Debug, Args)]
struct PublishArgs {
    #[arg(long)]
    title: String,
    #[command(flatten)]
    body: BodyFlags,
    /// A link to what the message is about
    #[arg(long)]
    url: Option<String>,
    /// A subscriber, such as bot:triage, hc:t12 or user; repeat it for each. The message is
    /// delivered to each, and the server's forward rules are skipped
    #[arg(long, value_name = "ADDRESS")]
    to: Vec<Address>,
    /// Check the forward rules even with --to
    #[arg(long, requires = "to")]
    rules: bool,
    /// Notify the sender and subscribers when the user tracks this message in Linear
    #[arg(long)]
    notify_on_linear: bool,
    /// The sender (default: hc:$HC_TERMINAL_ID)
    #[arg(long, value_name = "ADDRESS")]
    from: Option<Address>,
    /// A label; repeat it for each
    #[arg(long)]
    label: Vec<String>,
    /// The status to start in (default: new)
    #[arg(long)]
    status: Option<Status>,
    /// Raw JSON to keep with the message; - reads it from stdin
    #[arg(long, value_name = "JSON")]
    payload: Option<String>,
    /// A retry with the same key returns the message the first publish created
    #[arg(long, value_name = "KEY")]
    idempotency_key: Option<String>,
    /// A question for the person; --choice, --recommended, --multi and --context after it
    /// describe it
    #[arg(long, value_name = "PROMPT")]
    question: Vec<String>,
    #[command(flatten)]
    details: QuestionDetails,
    #[command(flatten)]
    review: ReviewFlags,
}

#[derive(Debug, Args)]
struct ListArgs {
    #[arg(long)]
    status: Option<Status>,
    /// Only messages addressed to this subscriber, such as bot:triage
    #[arg(long, value_name = "ADDRESS")]
    subscriber: Option<Address>,
    /// Only messages from this source, such as cli or feed:github
    #[arg(long)]
    source: Option<String>,
    /// At most this many (default: 100)
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    #[command(flatten)]
    format: MarkdownFlag,
}

#[derive(Debug, Args)]
struct MarkdownFlag {
    /// Print Markdown instead of text
    #[arg(long)]
    markdown: bool,
}

#[derive(Debug, Args)]
struct UpdateArgs {
    id: String,
    /// Apply only if the message is still at this version, as a number or as `show` prints it
    /// (v3); without it the current version is used, and a conflict is retried once
    #[arg(long, value_name = "N", value_parser = parse_version)]
    if_version: Option<u64>,
    #[arg(long, value_name = "ADDRESS")]
    add_subscriber: Vec<Address>,
    #[arg(long, value_name = "ADDRESS")]
    remove_subscriber: Vec<Address>,
    /// Add a question; --choice, --recommended, --multi and --context after it describe it
    #[arg(long, value_name = "PROMPT")]
    add_question: Vec<String>,
    #[command(flatten)]
    details: QuestionDetails,
    /// Remove a question, by id, with its answer
    #[arg(long, value_name = "ID")]
    remove_question: Vec<String>,
    #[arg(long)]
    status: Option<Status>,
    /// answered or dismissed; needs status done
    #[arg(long, value_parser = parse_resolution)]
    resolution: Option<Resolution>,
    #[arg(long)]
    title: Option<String>,
    #[command(flatten)]
    body: BodyFlags,
    #[arg(long, value_name = "LABEL")]
    add_label: Vec<String>,
    #[arg(long, value_name = "LABEL")]
    remove_label: Vec<String>,
    #[command(flatten)]
    review: ReviewFlags,
    /// Remove the review request
    #[arg(long, conflicts_with_all = ["review_file", "review_diff"])]
    no_review: bool,
    /// Notify the sender and subscribers when the user tracks this message in Linear
    #[arg(long, conflicts_with = "no_notify_on_linear")]
    notify_on_linear: bool,
    /// Do not notify the sender and subscribers when the user tracks this message in Linear
    #[arg(long, conflicts_with = "notify_on_linear")]
    no_notify_on_linear: bool,
}

#[derive(Debug, Args)]
struct ForwardArgs {
    id: String,
    /// A recipient, such as hc:t12 or bot:triage; repeat for each
    #[arg(long, required = true, value_name = "ADDRESS")]
    to: Vec<Address>,
    /// Append a note to the delivered copy; - reads it from stdin
    #[arg(long, value_name = "TEXT")]
    note: Option<String>,
    /// Forward only this version of the message
    #[arg(long, value_name = "N", value_parser = parse_version)]
    if_version: Option<u64>,
}

#[derive(Debug, Args)]
struct AnswerArgs {
    id: String,
    #[command(flatten)]
    flags: AnswerFlags,
    /// Finish the message: status done, resolution answered
    #[arg(long)]
    done: bool,
    /// Finish the message without answering it: status done, resolution dismissed
    #[arg(long, conflicts_with = "done")]
    dismiss: bool,
    /// Apply only if the message is still at this version, as a number or as `show` prints it
    /// (v3)
    #[arg(long, value_name = "N", value_parser = parse_version)]
    if_version: Option<u64>,
}

#[derive(Debug, Args)]
struct ReplyArgs {
    id: String,
    /// The reply, in Markdown; - reads it from stdin
    #[arg(long, value_name = "TEXT")]
    text: String,
    /// Who replies (default: hc:$HC_TERMINAL_ID, else the user)
    #[arg(long, value_name = "ADDRESS")]
    from: Option<Address>,
}

#[derive(Debug, Args)]
struct LinearArgs {
    id: String,
    /// Assign the issue to this Linear project (name, slugId or id); omitted by default
    #[arg(long, value_name = "PROJECT", conflicts_with_all = ["unlink", "no_project"])]
    project: Option<String>,
    /// Clear any project on the Linear issue when tracking again
    #[arg(long, conflicts_with_all = ["unlink", "project"])]
    no_project: bool,
    /// Stop watching the Linear issue and set its status to Canceled
    #[arg(long)]
    unlink: bool,
    /// Apply only if the message is still at this version, such as 3 or v3
    #[arg(long, value_name = "N", value_parser = parse_version)]
    if_version: Option<u64>,
}

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("target")
        .required(true)
        .args(["status", "waiting"])
))]
struct CountArgs {
    /// Count messages in this status
    #[arg(long)]
    status: Option<Status>,
    /// Count pending messages not actively tracked in Linear
    #[arg(long)]
    waiting: bool,
    /// Wait on the server until the count differs from N (or --timeout elapses)
    #[arg(long, value_name = "N")]
    wait: Option<u64>,
    /// Maximum wait for --wait, such as 30s or 5m (default: 5m, max: 10m)
    #[arg(long, requires = "wait", value_name = "DUR", value_parser = parse_health_timeout)]
    timeout: Option<u64>,
}

#[derive(Debug, Args)]
struct WatchArgs {
    /// Only changes that leave the message in this status
    #[arg(long)]
    status: Option<Status>,
    /// Only messages addressed to this subscriber
    #[arg(long, value_name = "ADDRESS")]
    subscriber: Option<Address>,
    /// Only messages from this source
    #[arg(long)]
    source: Option<String>,
    /// Only this message
    #[arg(long, value_name = "ID")]
    message: Option<String>,
    /// Only these event kinds (comma-separated or repeatable: created, updated, forwarded,
    /// answered, replied, linear, delivered, purged)
    #[arg(long = "event", value_name = "NAME", value_delimiter = ',')]
    events: Vec<EventName>,
    /// Start after this event sequence number; 0 replays every event (default: only new ones)
    #[arg(long, value_name = "SEQ")]
    after: Option<u64>,
    /// Exit after printing this many events
    #[arg(long, value_name = "N")]
    count: Option<usize>,
    /// Stop waiting after this duration, such as 30s or 5m (fails if --count was not reached)
    #[arg(long, value_name = "DUR", value_parser = parse_duration)]
    timeout: Option<Duration>,
}

fn parse_duration(text: &str) -> Result<Duration, String> {
    let signed = text
        .parse::<Span>()
        .and_then(|span| span.to_duration(SpanRelativeTo::days_are_24_hours()))
        .map_err(|err| format!("{text:?} is not a duration: {err}"))?;
    if signed.is_negative() {
        return Err(format!("{text:?} is negative"));
    }
    Duration::try_from(signed).map_err(|err| format!("{text:?} is out of range: {err}"))
}

fn parse_health_timeout(text: &str) -> Result<u64, String> {
    let duration = parse_duration(text)?;
    let secs = if duration.as_secs() == 0 && duration.subsec_nanos() > 0 {
        1
    } else {
        duration.as_secs()
    };
    if secs > HealthQuery::MAX_TIMEOUT {
        return Err(format!(
            "timeout exceeds {}s (10m)",
            HealthQuery::MAX_TIMEOUT
        ));
    }
    Ok(secs)
}

fn parse_version(text: &str) -> Result<u64, String> {
    text.strip_prefix('v')
        .unwrap_or(text)
        .parse()
        .map_err(|_| format!("{text:?} is not a version, such as 3 or v3"))
}

fn parse_resolution(text: &str) -> Result<Resolution, String> {
    match text {
        "answered" => Ok(Resolution::Answered),
        "dismissed" => Ok(Resolution::Dismissed),
        _ => Err(format!(
            "unknown resolution {text:?}, expected answered or dismissed"
        )),
    }
}

fn text_or_stdin(text: &str) -> Result<String> {
    if text != "-" {
        return Ok(text.to_string());
    }
    let mut input = String::new();
    io::stdin()
        .read_to_string(&mut input)
        .context("read stdin")?;
    Ok(input)
}

/// `--from`, else this agent's hc terminal.
fn identity(from: Option<Address>, context: &Context) -> Option<Address> {
    from.or_else(|| {
        context
            .terminal
            .as_ref()
            .map(|terminal| Address::new(AddressKind::Hc, terminal))
    })
}

fn main() -> ExitCode {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
    let mut out = Output::new(io::stdout().lock());
    match run(cli, &matches, &mut out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) if out.closed => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hc-inbox-cli: {}", describe(&err));
            ExitCode::FAILURE
        }
    }
}

/// Stdout, noting when the reader went away, as with `| head`. That ends the command without
/// failing it, unlike a broken pipe anywhere else, such as to the server.
struct Output<W> {
    inner: W,
    closed: bool,
}

impl<W: Write> Output<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            closed: false,
        }
    }

    fn note<T>(&mut self, result: io::Result<T>) -> io::Result<T> {
        if let Err(err) = &result
            && err.kind() == io::ErrorKind::BrokenPipe
        {
            self.closed = true;
        }
        result
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(buf);
        self.note(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        self.note(result)
    }
}

/// The error and its causes, leaving out a cause its message already quotes.
fn describe(err: &anyhow::Error) -> String {
    let mut text = String::new();
    for cause in err.chain() {
        let cause = cause.to_string();
        if !text.contains(&cause) {
            if !text.is_empty() {
                text.push_str(": ");
            }
            text.push_str(&cause);
        }
    }
    text
}

fn run(cli: Cli, matches: &ArgMatches, out: &mut impl Write) -> Result<()> {
    let command = match (cli.skill, cli.command) {
        (true, None) => {
            out.write_all(SKILL.as_bytes())?;
            return Ok(());
        }
        (true, Some(_)) => bail!("--skill takes no command"),
        (false, None) => bail!("no command given; see --help"),
        (false, Some(command)) => command,
    };
    let markdown = match &command {
        Command::List(ListArgs { format, .. }) | Command::Show { format, .. } => format.markdown,
        _ => false,
    };
    if markdown && cli.json {
        bail!("--markdown and --json can't be used together");
    }
    let (_, sub) = matches.subcommand().expect("a command was given");
    let client = Client::from_env()?;
    let context = Context::from_env()?;
    let json = cli.json;

    match command {
        Command::Publish(args) => {
            let request = publish_request(args, sub, &context)?;
            let message = client.publish(&request)?;
            if json {
                print_json(out, &message)
            } else {
                Ok(writeln!(out, "{}", message.id)?)
            }
        }
        Command::List(args) => {
            let messages = client.list(&ListQuery {
                status: args.status,
                subscriber: args.subscriber.map(|subscriber| subscriber.to_string()),
                source: args.source,
                limit: args.limit,
                omit_payload: false,
            })?;
            if json {
                print_json(out, &messages)
            } else if args.format.markdown {
                Ok(render::list_markdown(out, &messages)?)
            } else {
                Ok(render::list(out, &messages)?)
            }
        }
        Command::Count(args) => {
            let health = match args.wait {
                Some(if_count) => client.health_wait(&HealthQuery {
                    after: None,
                    status: args.status,
                    waiting: args.waiting,
                    if_count: Some(if_count),
                    timeout: Some(args.timeout.unwrap_or(HealthQuery::DEFAULT_TIMEOUT)),
                })?,
                None => client.health()?,
            };
            let count = if args.waiting {
                health.counts.waiting
            } else {
                health
                    .counts
                    .get(args.status.expect("clap requires status or waiting"))
            };
            Ok(writeln!(out, "{count}")?)
        }
        Command::Show { id, format } => {
            let message = client.get(&id)?;
            if json {
                print_json(out, &message)
            } else if format.markdown {
                Ok(render::show_markdown(out, &message)?)
            } else {
                Ok(render::show(out, &message)?)
            }
        }
        Command::Update(args) => {
            let id = args.id.clone();
            let if_version = args.if_version;
            let ops = update_ops(args, sub, &context)?;
            let message = update::patch(&client, &id, ops, if_version, &mut io::stderr())?;
            print_changed(out, &message, json)
        }
        Command::Forward(args) => {
            let note = args.note.as_deref().map(text_or_stdin).transpose()?;
            let message = update::patch(
                &client,
                &args.id,
                vec![Op::Forward { to: args.to, note }],
                args.if_version,
                &mut io::stderr(),
            )?;
            print_changed(out, &message, json)
        }
        Command::Answer(args) => {
            let answers = args::answers(sub, &args.flags)?;
            if answers.is_empty() && !args.done && !args.dismiss {
                bail!("give a --question to answer, --done or --dismiss");
            }
            let message = client.answer(
                &args.id,
                &AnswerRequest {
                    if_version: args.if_version,
                    answers,
                    done: args.done,
                    dismiss: args.dismiss,
                },
            )?;
            print_changed(out, &message, json)
        }
        Command::Reply(args) => {
            let message = client.reply(
                &args.id,
                &ReplyRequest {
                    from: identity(args.from, &context),
                    text: Some(text_or_stdin(&args.text)?),
                    answers: Vec::new(),
                },
            )?;
            print_changed(out, &message, json)
        }
        Command::Linear(args) => {
            if let Some(project) = &args.project
                && project.trim().is_empty()
            {
                bail!("--project cannot be empty; use --no-project to clear a project");
            }
            let message = if args.unlink {
                client.unlink_linear(
                    &args.id,
                    &LinearRequest {
                        if_version: args.if_version,
                        project: None,
                    },
                )?
            } else {
                let project = if args.no_project {
                    Some(String::new())
                } else {
                    args.project
                };
                client.track_linear(
                    &args.id,
                    &LinearRequest {
                        if_version: args.if_version,
                        project,
                    },
                )?
            };
            print_changed(out, &message, json)
        }
        Command::Watch(args) => {
            let filter = watch::Filter {
                status: args.status,
                subscriber: args.subscriber,
                source: args.source,
                message: args.message,
                events: args.events,
            };
            watch::run(&client, &filter, args.after, args.count, args.timeout, out)
        }
        Command::Triage(args) => triage::run(
            &client,
            args.subscriber.as_ref(),
            &mut io::stdin().lock(),
            out,
            &mut io::stderr(),
            json,
        ),
    }
}

fn print_json<T: serde::Serialize>(out: &mut impl Write, value: &T) -> Result<()> {
    serde_json::to_writer_pretty(&mut *out, value)?;
    writeln!(out)?;
    Ok(())
}

fn print_changed(out: &mut impl Write, message: &Message, json: bool) -> Result<()> {
    if json {
        print_json(out, message)
    } else {
        Ok(render::changed(out, message)?)
    }
}

fn publish_request(
    args: PublishArgs,
    matches: &ArgMatches,
    context: &Context,
) -> Result<PublishRequest> {
    if args.body.body.as_deref() == Some("-") && args.payload.as_deref() == Some("-") {
        bail!("only one of --body and --payload can read stdin");
    }
    let questions = args::questions(
        matches,
        "question",
        "question",
        &args.question,
        &args.details,
    )?;
    let payload = args
        .payload
        .as_deref()
        .map(|payload| -> Result<Payload> {
            let text = text_or_stdin(payload)?;
            Payload::from_json(text.trim()).context("--payload is not valid JSON")
        })
        .transpose()?;
    Ok(PublishRequest {
        title: args.title,
        body: args.body.read()?.unwrap_or_default(),
        url: args.url,
        source: Some("cli".to_string()),
        sender: identity(args.from, context),
        subscribers: args.to,
        payload,
        labels: args.label,
        questions: questions
            .into_iter()
            .map(|(_, question)| question)
            .collect(),
        review: args
            .review
            .request(matches, context)?
            .map(|(_, review)| review),
        status: args.status,
        idempotency_key: args.idempotency_key,
        rules: args.rules,
        notify_on_linear: args.notify_on_linear,
    })
}

/// The operations the flags ask for, in the order they were given.
fn update_ops(args: UpdateArgs, matches: &ArgMatches, context: &Context) -> Result<Vec<Op>> {
    let mut ops: Vec<(usize, Op)> = Vec::new();
    let mut add = |id: &str, values: Vec<Op>| {
        ops.extend(args::positions(matches, id).into_iter().zip(values));
    };
    add(
        "add_subscriber",
        args.add_subscriber
            .into_iter()
            .map(Op::AddSubscriber)
            .collect(),
    );
    add(
        "remove_subscriber",
        args.remove_subscriber
            .into_iter()
            .map(Op::RemoveSubscriber)
            .collect(),
    );
    add(
        "remove_question",
        args.remove_question
            .into_iter()
            .map(Op::RemoveQuestion)
            .collect(),
    );
    add(
        "status",
        args.status.into_iter().map(Op::SetStatus).collect(),
    );
    add(
        "resolution",
        args.resolution.into_iter().map(Op::SetResolution).collect(),
    );
    add("title", args.title.into_iter().map(Op::SetTitle).collect());
    add(
        "add_label",
        args.add_label.into_iter().map(Op::AddLabel).collect(),
    );
    add(
        "remove_label",
        args.remove_label.into_iter().map(Op::RemoveLabel).collect(),
    );
    add(
        "no_review",
        args.no_review
            .then_some(Op::SetReview(None))
            .into_iter()
            .collect(),
    );
    add(
        "notify_on_linear",
        args.notify_on_linear
            .then_some(Op::SetNotifyOnLinear(true))
            .into_iter()
            .collect(),
    );
    add(
        "no_notify_on_linear",
        args.no_notify_on_linear
            .then_some(Op::SetNotifyOnLinear(false))
            .into_iter()
            .collect(),
    );
    if let Some(body) = args.body.read()? {
        let id = if args.body.body.is_some() {
            "body"
        } else {
            "file"
        };
        add(id, vec![Op::SetBody(body)]);
    }
    ops.extend(
        args::questions(
            matches,
            "add_question",
            "add-question",
            &args.add_question,
            &args.details,
        )?
        .into_iter()
        .map(|(at, question)| (at, Op::AddQuestion(question))),
    );
    if let Some((at, review)) = args.review.request(matches, context)? {
        ops.push((at, Op::SetReview(Some(review))));
    }
    if ops.is_empty() {
        return Err(anyhow!("nothing to update; see hc-inbox-cli update --help"));
    }
    ops.sort_by_key(|(at, _)| *at);
    Ok(ops.into_iter().map(|(_, op)| op).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<(Cli, ArgMatches), clap::Error> {
        let matches = Cli::command()
            .try_get_matches_from(std::iter::once("hc-inbox-cli").chain(args.iter().copied()))?;
        Ok((Cli::from_arg_matches(&matches)?, matches))
    }

    fn context() -> Context {
        Context {
            terminal: Some("t12".into()),
            cwd: PathBuf::from("/work"),
        }
    }

    fn ops(args: &[&str]) -> Result<Vec<Op>> {
        let (cli, matches) = parse(args)?;
        let Some(Command::Update(update)) = cli.command else {
            panic!("not an update");
        };
        update_ops(update, matches.subcommand().unwrap().1, &context())
    }

    #[test]
    fn update_flags_become_ops_in_order() {
        let ops = ops(&[
            "update",
            "msg_x",
            "--status",
            "pending",
            "--add-subscriber",
            "bot:me",
            "--add-question",
            "Reply now?",
            "--choice",
            "Yes",
            "--choice",
            "Draft only",
            "--add-label",
            "ci",
            "--title",
            "T",
            "--no-review",
        ])
        .unwrap();
        assert_eq!(
            serde_json::to_value(&ops).unwrap(),
            serde_json::json!([
                { "set_status": "pending" },
                { "add_subscriber": { "kind": "bot", "address": "me" } },
                { "add_question": { "prompt": "Reply now?", "choices": ["Yes", "Draft only"],
                                    "multi": false } },
                { "add_label": "ci" },
                { "set_title": "T" },
                { "set_review": null },
            ])
        );
    }

    #[test]
    fn if_version_takes_the_number_or_the_shown_form() {
        for (given, expected) in [("3", 3), ("v3", 3)] {
            let (cli, _) =
                parse(&["update", "msg_x", "--if-version", given, "--title", "T"]).unwrap();
            let Some(Command::Update(update)) = cli.command else {
                panic!("not an update");
            };
            assert_eq!(update.if_version, Some(expected));
        }
        assert!(parse(&["update", "msg_x", "--if-version", "vv3"]).is_err());
        assert!(parse(&["answer", "msg_x", "--if-version", "v2", "--done"]).is_ok());
    }

    #[test]
    fn update_maps_every_op() {
        let ops = ops(&[
            "update",
            "msg_x",
            "--remove-subscriber",
            "user",
            "--remove-question",
            "q1",
            "--status",
            "done",
            "--resolution",
            "dismissed",
            "--body",
            "b",
            "--remove-label",
            "ci",
            "--review-file",
            "plan.md",
        ])
        .unwrap();
        assert_eq!(
            ops,
            [
                Op::RemoveSubscriber(Address::user()),
                Op::RemoveQuestion("q1".into()),
                Op::SetStatus(Status::Done),
                Op::SetResolution(Resolution::Dismissed),
                Op::SetBody("b".into()),
                Op::RemoveLabel("ci".into()),
                Op::SetReview(Some(hc_inbox_proto::ReviewRequest::File {
                    path: PathBuf::from("/work").join("plan.md").display().to_string(),
                    terminal: None,
                })),
            ]
        );
        assert!(self::ops(&["update", "msg_x"]).is_err());
        assert!(self::ops(&["update", "msg_x", "--resolution", "maybe"]).is_err());
        assert!(parse(&["linear", "msg_x", "--unlink", "--if-version", "v4"]).is_ok());
        assert!(parse(&["linear", "msg_x", "--project", "Gradual"]).is_ok());
        assert!(parse(&["linear", "msg_x", "--no-project"]).is_ok());
        assert!(parse(&["linear", "msg_x", "--unlink", "--project", "Gradual"]).is_err());
        assert!(parse(&["linear", "msg_x", "--no-project", "--project", "Gradual"]).is_err());
        assert_eq!(
            self::ops(&["update", "msg_x", "--notify-on-linear"]).unwrap(),
            [Op::SetNotifyOnLinear(true)]
        );
        assert_eq!(
            self::ops(&["update", "msg_x", "--no-notify-on-linear"]).unwrap(),
            [Op::SetNotifyOnLinear(false)]
        );
        assert!(
            parse(&[
                "update",
                "msg_x",
                "--notify-on-linear",
                "--no-notify-on-linear"
            ])
            .is_err()
        );
    }

    #[test]
    fn publish_fills_source_and_sender() {
        let (cli, matches) = parse(&[
            "publish",
            "--title",
            "T",
            "--to",
            "bot:triage",
            "--question",
            "Ok?",
            "--payload",
            "{\"n\": 18446744073709551617}",
        ])
        .unwrap();
        let Some(Command::Publish(args)) = cli.command else {
            panic!("not a publish");
        };
        let request = publish_request(args, matches.subcommand().unwrap().1, &context()).unwrap();
        assert_eq!(request.source.as_deref(), Some("cli"));
        assert_eq!(request.sender, Some(Address::new(AddressKind::Hc, "t12")));
        assert_eq!(
            request.subscribers,
            [Address::new(AddressKind::Bot, "triage")]
        );
        assert_eq!(request.questions[0].prompt, "Ok?");
        assert_eq!(
            request.payload.unwrap().get(),
            "{\"n\": 18446744073709551617}"
        );
    }

    #[test]
    fn json_and_skill_need_no_command() {
        assert!(parse(&["--skill"]).unwrap().0.skill);
        assert!(parse(&["list", "--json"]).unwrap().0.json);
        assert!(parse(&["--json", "list"]).unwrap().0.json);
        let (cli, matches) = parse(&["--skill", "list"]).unwrap();
        let err = run(cli, &matches, &mut Vec::new()).unwrap_err();
        assert_eq!(err.to_string(), "--skill takes no command");
    }

    #[test]
    fn markdown_excludes_json_and_is_only_for_list_and_show() {
        assert!(parse(&["list", "--markdown"]).is_ok());
        assert!(parse(&["show", "msg_x", "--markdown"]).is_ok());
        for args in [
            &["list", "--json", "--markdown"][..],
            &["list", "--markdown", "--json"],
            &["--json", "list", "--markdown"],
            &["--json", "show", "msg_x", "--markdown"],
        ] {
            let (cli, matches) = parse(args).unwrap();
            let err = run(cli, &matches, &mut Vec::new()).unwrap_err();
            assert_eq!(
                err.to_string(),
                "--markdown and --json can't be used together",
                "{args:?}"
            );
        }
        assert!(parse(&["update", "msg_x", "--markdown"]).is_err());
    }

    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_a_closed_stdout_counts_as_closed() {
        let mut out = Output::new(ClosedPipe);
        assert!(serde_json::to_writer(&mut out, &[1, 2]).is_err());
        assert!(out.closed);

        let mut out = Output::new(Vec::new());
        writeln!(out, "fine").unwrap();
        assert!(!out.closed);
    }

    #[test]
    fn describe_skips_causes_already_quoted() {
        let err = anyhow!("os error 2").context("cannot connect: os error 2");
        assert_eq!(describe(&err), "cannot connect: os error 2");
        let err = anyhow!("os error 2").context("read plan.md");
        assert_eq!(describe(&err), "read plan.md: os error 2");
    }

    /// Every `hc-inbox-cli` command in SKILL.md parses, with shell variables standing for 1, so
    /// the skill can't drift from the CLI.
    #[test]
    fn skill_commands_parse() {
        let mut checked = 0;
        let mut in_sh = false;
        for line in SKILL.lines() {
            let line = line.trim();
            if line.starts_with("```") {
                in_sh = line == "```sh";
                continue;
            }
            let Some(start) = line.find("hc-inbox-cli ").filter(|_| in_sh) else {
                continue;
            };
            let command = line[start..].trim_end_matches(')');
            let words: Vec<String> = shell_words::split(command)
                .unwrap_or_else(|err| panic!("{command}: {err}"))
                .into_iter()
                .map(|word| {
                    if word.starts_with('$') {
                        "1".into()
                    } else {
                        word
                    }
                })
                .collect();
            let matches = Cli::command()
                .try_get_matches_from(&words)
                .unwrap_or_else(|err| panic!("{command}:\n{err}"));
            Cli::from_arg_matches(&matches).unwrap();
            checked += 1;
        }
        assert!(checked >= 8, "only {checked} commands found in SKILL.md");
    }
}
