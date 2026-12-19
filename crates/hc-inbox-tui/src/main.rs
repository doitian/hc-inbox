use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use hc_inbox_proto::machine;
use hc_inbox_tui::Options;

const ENVIRONMENT: &str = "\
Environment:
  HC_INBOX_SOCKET  the server's Unix socket (default: $XDG_RUNTIME_DIR/hc-inbox/server.sock,
                   or ~/Library/Caches/hc-inbox/server.sock on macOS), or on Windows its named
                   pipe (default: \\\\.\\pipe\\hc-inbox-%USERNAME%)
  HC_INBOX_URL     use the server's TCP listener instead, as http://host:port
  HC_INBOX_TOKEN   the bearer token for HC_INBOX_URL
  HC_TERMINAL_ID   this terminal in hc, left out of the forward and chat lists
  HC_INBOX_HC      the hc to run when it is not on PATH";

const ON_HELP: &str = "\
The machines whose servers to follow, comma separated and repeatable; !NAME leaves one out \
and local is this one (default: local). The inbox shows every machine's messages, each change \
goes to the machine of its message, and forward and chat offer that machine's agents. Another \
machine is reached through hc exec, running hc-inbox-cli there; reviews of its messages open \
only in hc-inbox-tui on that machine";

/// Work through pending hc-inbox messages: answer, review, forward, finish.
#[derive(Debug, Parser)]
#[command(name = "hc-inbox-tui", version, about, after_help = ENVIRONMENT)]
struct Cli {
    /// Start with triage and done messages shown too
    #[arg(long)]
    all: bool,
    #[arg(long, value_name = "MACHINES", help = "The machines whose servers to follow (default: local)", long_help = ON_HELP)]
    on: Vec<String>,
    /// The plannotator-tui that opens review requests
    #[arg(long, value_name = "PATH", default_value = "plannotator-tui")]
    plannotator: PathBuf,
    /// The hc that lists terminals to forward to (default: $HC_INBOX_HC, else hc)
    #[arg(long, value_name = "PATH")]
    hc: Option<PathBuf>,
    /// The hc-bot that tells which terminals are bots
    #[arg(long, value_name = "PATH", default_value = "hc-bot")]
    hc_bot: PathBuf,
}

fn options(cli: Cli) -> Result<Options> {
    let hc: PathBuf = cli.hc.unwrap_or_else(machine::hc_program);
    let servers = machine::resolve(&hc, &cli.on)?
        .into_iter()
        .map(|target| Ok((target.name().to_string(), target.endpoint(&hc)?)))
        .collect::<Result<_>>()?;
    Ok(Options {
        servers,
        plannotator: cli.plannotator,
        hc,
        hc_bot: cli.hc_bot,
        show_all: cli.all,
    })
}

fn main() -> ExitCode {
    let options = match options(Cli::parse()) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("hc-inbox-tui: {err}");
            return ExitCode::FAILURE;
        }
    };
    match hc_inbox_tui::run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hc-inbox-tui: {err:#}");
            ExitCode::FAILURE
        }
    }
}
