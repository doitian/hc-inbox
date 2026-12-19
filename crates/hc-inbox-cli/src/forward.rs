//! `--on MACHINE`: runs this command, without `--on`, with `hc-inbox-cli` on that machine, its
//! stdin, stdout and stderr connected to this one's as it runs, and exits with its exit code.
//!
//! `hc exec` hands output back only once the command ends, and hc streams only terminals, so
//! the command goes the way hc itself reaches the machine, as `hc machine ls` records it: `ssh
//! TARGET LINE`, or with `via` the target command with the line as its last argument. The
//! program it runs there is the `hc-inbox-cli` that machine's hc finds on its `PATH`, and it
//! asks that hc, with `hc exec` there, for the server hc's own environment names (see
//! [`endpoint_from_hc`]), so a shell from ssh can't point it at another, and no token is ever
//! a command argument.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};
use hc_inbox_proto::Endpoint;
use hc_inbox_proto::machine::{self, LOCAL, Machine, Target};
use hc_inbox_proto::remote::{self, PROGRAM};

/// The ssh to run, when it is not `ssh` on `PATH`.
pub const SSH_ENV: &str = "HC_INBOX_SSH";

/// Set on a command run there that doesn't read stdin: it ends when stdin does, which is when
/// the ssh from here goes away, so it doesn't outlive the command here.
pub const ENDS_WITH_STDIN_ENV: &str = "HC_INBOX_ENDS_WITH_STDIN";

const HC_SESSION_ENV: &str = "HC_SESSION";
const HC_SOCKET_ENV: &str = "HC_SOCKET";

/// The hc there, set on the command run there: it reaches the server that `hc exec` there,
/// and so the TUI, would.
pub const ENDPOINT_FROM_HC_ENV: &str = "HC_INBOX_ENDPOINT_FROM_HC";

/// A server as `hc-inbox-cli api endpoint` prints it.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolved {
    Socket(PathBuf),
    Url { url: String, token: Option<String> },
}

impl From<Endpoint> for Resolved {
    fn from(endpoint: Endpoint) -> Self {
        match endpoint {
            Endpoint::Local(path) => Resolved::Socket(path),
            Endpoint::Tcp { authority, token } => Resolved::Url {
                url: format!("http://{authority}"),
                token,
            },
            Endpoint::Machine { .. } => unreachable!("the environment names no machine"),
        }
    }
}

impl Resolved {
    fn endpoint(self) -> Result<Endpoint> {
        Ok(match self {
            Resolved::Socket(path) => Endpoint::Local(path),
            Resolved::Url { url, token } => Endpoint::from_url(&url, token)?,
        })
    }
}

/// With [`ENDPOINT_FROM_HC_ENV`] set, the server that hc's environment here names, read from
/// `hc exec -- hc-inbox-cli api endpoint`'s output.
pub fn endpoint_from_hc() -> Result<Option<Endpoint>> {
    let Some(hc) = std::env::var_os(ENDPOINT_FROM_HC_ENV).filter(|hc| !hc.is_empty()) else {
        return Ok(None);
    };
    let program = std::env::current_exe().context("cannot find this program")?;
    let output = Command::new(&hc)
        .arg("exec")
        .arg("--")
        .arg(&program)
        .args(["api", "endpoint"])
        .env_remove(ENDPOINT_FROM_HC_ENV)
        .env_remove(ENDS_WITH_STDIN_ENV)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {}", PathBuf::from(&hc).display()))?;
    if !output.status.success() {
        bail!(
            "cannot ask hc here for its hc-inbox server: {}",
            remote::hc_error(&String::from_utf8_lossy(&output.stderr))
        );
    }
    let resolved: Resolved = serde_json::from_slice(&output.stdout)
        .context("cannot read the hc-inbox server hc here names")?;
    resolved.endpoint().map(Some)
}

/// The one machine `--on` names: `None` for this one.
pub fn target(on: &str) -> Result<Option<Machine>> {
    let name = on.trim();
    if name.is_empty() || name.contains(',') || name.starts_with('!') {
        bail!("--on takes one machine, such as --on d7l, not {on:?}");
    }
    if name == LOCAL {
        return Ok(None);
    }
    let hc = machine::hc_program();
    let machines = machine::machines(&hc)?;
    match machine::select(&[name.to_string()], &machines)?.as_slice() {
        [Target::Remote(name)] => Ok(machines.into_iter().find(|m| &m.name == name)),
        _ => Ok(None),
    }
}

/// `args` (without the program) with the one `--on VALUE` or `--on=VALUE` taken out; what
/// follows `--` is left alone, as it is no option. clap has parsed them already and takes no
/// value that starts with `--`, so every `--on` before `--` is the flag, and a second one,
/// even after the subcommand, is refused rather than left to override the first.
pub fn without_on(args: impl IntoIterator<Item = OsString>) -> Result<Vec<OsString>> {
    let mut kept = Vec::new();
    let mut found = 0;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            kept.push(arg);
            kept.extend(args);
            break;
        }
        if arg == "--on" {
            found += 1;
            args.next();
        } else if arg.to_str().is_some_and(|arg| arg.starts_with("--on=")) {
            found += 1;
        } else {
            kept.push(arg);
        }
    }
    if found > 1 {
        bail!("--on takes one machine, and it is given {found} times");
    }
    Ok(kept)
}

/// `word` quoted for a POSIX shell.
fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The shell line that runs `program` under `env` with `env_args` (unsets and settings) and
/// `args` there.
fn line(program: &str, env_args: &[String], args: &[OsString]) -> Result<String> {
    let mut words = vec![quote("env")];
    words.extend(env_args.iter().map(|word| quote(word)));
    words.push(quote(program));
    for arg in args {
        let arg = arg
            .to_str()
            .ok_or_else(|| anyhow!("{arg:?} is not UTF-8, which a shell line there needs"))?;
        words.push(quote(arg));
    }
    Ok(words.join(" "))
}

/// `host` and `-p PORT` from an ssh target like hc's `user@host:2222`.
fn ssh_target(target: &str) -> (Vec<String>, String) {
    if let Some((host, port)) = target.rsplit_once(':')
        && !host.contains(':')
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return (vec!["-p".into(), port.into()], host.into());
    }
    (Vec::new(), target.into())
}

/// The command that runs `line` on `machine`.
fn command(machine: &Machine, line: &str) -> Result<Command> {
    let target = machine
        .target
        .as_deref()
        .ok_or_else(|| anyhow!("hc machine ls gives no target for {}", machine.name))?;
    if machine.via {
        let mut command = Command::new("sh");
        command.args(["-c", &format!("{target} \"$1\""), "sh", line]);
        return Ok(command);
    }
    let ssh = std::env::var_os(SSH_ENV)
        .filter(|ssh| !ssh.is_empty())
        .map_or_else(|| PathBuf::from("ssh"), PathBuf::from);
    let (options, host) = ssh_target(target);
    let mut command = Command::new(ssh);
    command.arg("-T").args(options).arg(host).arg(line);
    Ok(command)
}

/// The `hc-inbox-cli` and the `hc` that `machine`'s hc finds; nothing else of its environment.
fn program(machine: &str) -> Result<(String, String)> {
    let hc = machine::hc_program();
    let script = format!("command -v {PROGRAM} && command -v hc");
    let output = Command::new(&hc)
        .args(["exec", "--on", machine, "--", "sh", "-c", &script])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {}", hc.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines().filter(|line| !line.is_empty());
    if let (Some(program), Some(hc)) = (lines.next(), lines.next())
        && output.status.success()
    {
        return Ok((program.to_string(), hc.to_string()));
    }
    let stderr = remote::hc_error(&String::from_utf8_lossy(&output.stderr));
    if stderr.is_empty() {
        bail!("{PROGRAM} is not installed on {machine}");
    }
    bail!("cannot find {PROGRAM} on {machine}: {stderr}")
}

/// `env` arguments that point hc there at the core this hc reaches, the machine's session (or
/// the default one), whatever the shell from ssh sets: hc gives a program it runs neither
/// variable, and reaches that core as `hc connect --session SESSION` would.
fn core_selector(machine: &Machine) -> Vec<String> {
    let mut words = vec!["-u".to_string(), HC_SOCKET_ENV.to_string()];
    match machine
        .session
        .as_deref()
        .filter(|session| !session.is_empty())
    {
        Some(session) => words.push(format!("{HC_SESSION_ENV}={session}")),
        None => words.extend(["-u".to_string(), HC_SESSION_ENV.to_string()]),
    }
    words
}

/// Runs `args` on `machine` and exits as it does, passing stdin on when `stdin` is set.
pub fn run(machine: &Machine, args: &[OsString], stdin: bool) -> Result<ExitCode> {
    let (program, hc) = program(&machine.name)?;
    let mut env = core_selector(machine);
    env.push(format!("{ENDPOINT_FROM_HC_ENV}={hc}"));
    if !stdin {
        env.push(format!("{ENDS_WITH_STDIN_ENV}=1"));
    }
    let line = line(&program, &env, args)?;
    let mut child = command(machine, &line)?
        .stdin(if stdin {
            Stdio::inherit()
        } else {
            Stdio::piped()
        })
        .spawn()
        .with_context(|| format!("cannot reach {}", machine.name))?;
    // Held open, never written, until it ends.
    let _held = child.stdin.take();
    let status = child.wait()?;
    let code = status.code().unwrap_or(1);
    if code == 255 && !machine.via {
        eprintln!("hc-inbox-cli: ssh to {} ended with 255", machine.name);
    }
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn without_on_drops_the_one_on_and_its_value() {
        assert_eq!(
            without_on(args(&["--on", "d7l", "list", "--json"])).unwrap(),
            args(&["list", "--json"])
        );
        assert_eq!(
            without_on(args(&["show", "--on=d7l", "--", "--on=literal", "--on"])).unwrap(),
            args(&["show", "--", "--on=literal", "--on"])
        );
        for twice in [
            &["--on", "d7l", "list", "--on", "other"][..],
            &["--on=d7l", "list", "--on=d7l"][..],
        ] {
            let err = without_on(args(twice)).unwrap_err();
            assert!(err.to_string().contains("given 2 times"), "{err}");
        }
    }

    #[test]
    fn one_machine_only() {
        for on in ["a,b", "!a", " "] {
            assert!(target(on).is_err(), "{on}");
        }
        assert!(target("local").unwrap().is_none());
    }

    #[test]
    fn the_line_keeps_every_argument_whole() {
        let line = line(
            "/bin/hc-inbox-cli",
            &["A=b c".into()],
            &args(&["publish", "--title", "it's $HOME `x`"]),
        )
        .unwrap();
        assert_eq!(
            line,
            r"'env' 'A=b c' '/bin/hc-inbox-cli' 'publish' '--title' 'it'\''s $HOME `x`'"
        );
        let output = Command::new("sh")
            .args(["-c", &format!("printf '%s\\n' {line}")])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "env\nA=b c\n/bin/hc-inbox-cli\npublish\n--title\nit's $HOME `x`\n"
        );
    }

    #[test]
    fn a_resolved_server_reads_back_as_it_was() {
        for endpoint in [
            Endpoint::Local("/run/user/1/hc-inbox/server.sock".into()),
            Endpoint::Tcp {
                authority: "127.0.0.1:7000".into(),
                token: Some("t".into()),
            },
        ] {
            let json = serde_json::to_string(&Resolved::from(endpoint.clone())).unwrap();
            let back: Resolved = serde_json::from_str(&json).unwrap();
            assert_eq!(back.endpoint().unwrap(), endpoint, "{json}");
        }
    }

    #[test]
    fn hc_there_is_bound_to_the_machines_core() {
        let mut machine = Machine {
            name: "d7l".into(),
            state: "connected".into(),
            why: None,
            target: Some("d7l".into()),
            via: false,
            session: Some("work".into()),
        };
        assert_eq!(
            core_selector(&machine),
            ["-u", "HC_SOCKET", "HC_SESSION=work"]
        );
        machine.session = None;
        assert_eq!(
            core_selector(&machine),
            ["-u", "HC_SOCKET", "-u", "HC_SESSION"]
        );
    }

    #[test]
    fn an_ssh_target_with_a_port_becomes_p() {
        assert_eq!(
            ssh_target("can@10.0.0.7:2222"),
            (
                vec!["-p".to_string(), "2222".to_string()],
                "can@10.0.0.7".into()
            )
        );
        assert_eq!(ssh_target("vps"), (Vec::new(), "vps".into()));
    }
}
