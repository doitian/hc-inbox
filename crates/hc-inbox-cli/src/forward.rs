//! `--on MACHINE`: runs this command, without `--on`, with `hc-inbox-cli` on that machine, its
//! stdin, stdout and stderr connected to this one's as it runs, and exits with its exit code.
//!
//! `hc exec` hands output back only once the command ends, and hc streams only terminals, so
//! the command goes the way hc itself reaches the machine, as `hc machine ls` records it: `ssh
//! TARGET LINE`, or with `via` the target command with the line as its last argument. The
//! program it runs there is the `hc-inbox-cli` that machine's hc finds on its `PATH`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};
use hc_inbox_proto::endpoint;
use hc_inbox_proto::machine::{self, LOCAL, Machine, Target};
use hc_inbox_proto::remote::{self, PROGRAM};

/// The ssh to run, when it is not `ssh` on `PATH`.
pub const SSH_ENV: &str = "HC_INBOX_SSH";

/// Set on a command run there that doesn't read stdin: it ends when stdin does, which is when
/// the ssh from here goes away, so it doesn't outlive the command here.
pub const ENDS_WITH_STDIN_ENV: &str = "HC_INBOX_ENDS_WITH_STDIN";

/// What the command there needs from hc's environment there, which a shell from ssh may lack.
const CARRIED: [&str; 4] = [
    "XDG_RUNTIME_DIR",
    endpoint::SOCKET_ENV,
    endpoint::URL_ENV,
    endpoint::TOKEN_ENV,
];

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

/// The shell line that runs `program` with `env` set and `args` there.
fn line(program: &str, env: &[String], args: &[OsString]) -> Result<String> {
    let mut words = vec![quote("env")];
    words.extend(env.iter().map(|var| quote(var)));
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

/// The `hc-inbox-cli` that `machine`'s hc finds and the [`CARRIED`] variables hc has there,
/// as `NAME=VALUE`.
fn program(machine: &str) -> Result<(String, Vec<String>)> {
    let hc = machine::hc_program();
    let script = format!(
        "command -v {PROGRAM} && {{ env | grep -E '^({})='; true; }}",
        CARRIED.join("|")
    );
    let output = Command::new(&hc)
        .args(["exec", "--on", machine, "--", "sh", "-c", &script])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {}", hc.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    if let Some(path) = lines.next().filter(|path| !path.is_empty())
        && output.status.success()
    {
        return Ok((path.to_string(), lines.map(str::to_string).collect()));
    }
    let stderr = remote::hc_error(&String::from_utf8_lossy(&output.stderr));
    if stderr.is_empty() {
        bail!("{PROGRAM} is not installed on {machine}");
    }
    bail!("cannot find {PROGRAM} on {machine}: {stderr}")
}

/// Runs `args` on `machine` and exits as it does, passing stdin on when `stdin` is set.
pub fn run(machine: &Machine, args: &[OsString], stdin: bool) -> Result<ExitCode> {
    let (program, mut env) = program(&machine.name)?;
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
