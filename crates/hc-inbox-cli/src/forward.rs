//! `--on MACHINE`: runs this command, without `--on`, with `hc-inbox-cli` on that machine
//! through `hc exec`, and hands back what it wrote and its exit code. `hc exec` returns the output
//! once the command ends and ends it after [`TIMEOUT_SECS`].

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context as _, Result, bail};
use hc_inbox_proto::machine::{self, LOCAL, Target};
use hc_inbox_proto::remote::{self, PROGRAM};

/// The longest `hc exec` allows.
pub const TIMEOUT_SECS: u64 = 600;

/// The one machine `--on` names: `None` for this one.
pub fn target(on: &str) -> Result<Option<String>> {
    let name = on.trim();
    if name.is_empty() || name.contains(',') || name.starts_with('!') {
        bail!("--on takes one machine, such as --on d7l, not {on:?}");
    }
    if name == LOCAL {
        return Ok(None);
    }
    match machine::resolve(&machine::hc_program(), &[name.to_string()])?.as_slice() {
        [Target::Remote(name)] => Ok(Some(name.clone())),
        _ => Ok(None),
    }
}

/// `args` (without the program) with each `--on VALUE` and `--on=VALUE` taken out. clap has
/// parsed them already, so every `--on` among them is the flag.
pub fn without_on(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut kept = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--on" {
            args.next();
        } else if !arg.to_str().is_some_and(|arg| arg.starts_with("--on=")) {
            kept.push(arg);
        }
    }
    kept
}

/// Whether the command reads stdin: a `-` value, or `triage`'s actions.
pub fn reads_stdin(args: &[OsString], triage: bool) -> bool {
    triage || args.iter().any(|arg| arg == "-")
}

/// Runs `args` on `machine` and passes on what it wrote, feeding it stdin when `stdin` is set
/// (`hc exec -i` waits for its end before starting the command).
pub fn run(machine: &str, args: &[OsString], stdin: bool) -> Result<ExitCode> {
    let hc = machine::hc_program();
    let mut command = Command::new(&hc);
    command
        .args(["exec", "--on", machine, "--timeout"])
        .arg(TIMEOUT_SECS.to_string());
    if stdin {
        command.arg("-i");
    }
    let output = command
        .arg("--")
        .arg(PROGRAM)
        .args(args)
        .stdin(if stdin {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .output()
        .with_context(|| format!("cannot run {}", hc.display()))?;
    io::stdout().write_all(&output.stdout)?;
    io::stdout().flush()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let error = remote::hc_error(&stderr);
    if error != stderr.trim() {
        // hc's own error, as JSON: the command didn't run there.
        eprintln!("hc-inbox-cli: cannot run it on {machine}: {error}");
    } else {
        io::stderr().write_all(&output.stderr)?;
    }
    let code = output.status.code().unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

/// `triage` on another machine gets its actions all at once, so they must come from a pipe.
pub fn check_triage(triage: bool) -> Result<()> {
    if triage && io::stdin().is_terminal() {
        bail!(
            "triage on another machine reads its actions from a pipe, such as \
             printf 'd\\n' | hc-inbox-cli --on MACHINE triage"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn without_on_drops_each_on_and_its_value() {
        assert_eq!(
            without_on(args(&["--on", "d7l", "list", "--on=d7l", "--json"])),
            args(&["list", "--json"])
        );
    }

    #[test]
    fn one_machine_only() {
        for on in ["a,b", "!a", " "] {
            assert!(target(on).is_err(), "{on}");
        }
        assert_eq!(target("local").unwrap(), None);
    }

    #[test]
    fn stdin_goes_along_for_a_dash_or_triage() {
        assert!(reads_stdin(&args(&["reply", "x", "--text", "-"]), false));
        assert!(reads_stdin(&args(&["triage"]), true));
        assert!(!reads_stdin(&args(&["list"]), false));
    }
}
