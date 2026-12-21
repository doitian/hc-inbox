use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use hc_inbox_proto::Endpoint;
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

/// Work through pending hc-inbox messages: answer, review, forward, finish.
#[derive(Debug, Parser)]
#[command(name = "hc-inbox-tui", version, about, after_help = ENVIRONMENT)]
struct Cli {
    /// Start with triage and done messages shown too
    #[arg(long)]
    all: bool,
    /// Leave terminal mouse capture off so plain mouse drag selects text
    #[arg(long)]
    no_mouse: bool,
    /// The plannotator-tui that opens review requests
    #[arg(long, value_name = "PATH", default_value = "plannotator-tui")]
    plannotator: PathBuf,
    /// The hc that lists terminals (default: $HC_INBOX_HC, else hc)
    #[arg(long, value_name = "PATH")]
    hc: Option<PathBuf>,
    /// The hc-bot that tells which terminals are bots
    #[arg(long, value_name = "PATH", default_value = "hc-bot")]
    hc_bot: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let endpoint = match Endpoint::from_env() {
        Ok(endpoint) => endpoint,
        Err(err) => {
            eprintln!("hc-inbox-tui: {err}");
            return ExitCode::FAILURE;
        }
    };
    let options = Options {
        endpoint,
        plannotator: cli.plannotator,
        hc: cli.hc.unwrap_or_else(|| {
            std::env::var_os("HC_INBOX_HC")
                .filter(|path| !path.is_empty())
                .map_or_else(|| PathBuf::from("hc"), PathBuf::from)
        }),
        hc_bot: cli.hc_bot,
        show_all: cli.all,
        mouse: !cli.no_mouse,
    };
    match hc_inbox_tui::run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hc-inbox-tui: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::Cli;

    #[test]
    fn mouse_capture_is_enabled_until_no_mouse_is_passed() {
        let defaults = Cli::try_parse_from(["hc-inbox-tui"]).unwrap();
        assert!(!defaults.no_mouse);

        let opted_out = Cli::try_parse_from(["hc-inbox-tui", "--no-mouse"]).unwrap();
        assert!(opted_out.no_mouse);
    }
}
