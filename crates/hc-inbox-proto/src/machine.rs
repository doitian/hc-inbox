//! `--on`: which machines' servers a client talks to, chosen from the machines herdr-core
//! (`hc machine ls`) reaches, with the selector rules of `hcs`.
//!
//! Each `--on` value is a comma-separated list of machine names, and `!NAME` leaves one out;
//! `local` is this computer. Without `--on` the selection is `local`; with only names to leave
//! out, it starts from `local` and every connected machine, as in `hcs`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

pub const LOCAL: &str = "local";
/// The hc that lists and reaches other machines, when it is not `hc` on `PATH`.
pub const HC_ENV: &str = "HC_INBOX_HC";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Local,
    Remote(String),
}

impl Target {
    /// `local`, or the machine's name.
    pub fn name(&self) -> &str {
        match self {
            Target::Local => LOCAL,
            Target::Remote(name) => name,
        }
    }

    /// Where its server is: `$HC_INBOX_URL` or the socket here, else that machine through `hc`.
    #[cfg(feature = "client")]
    pub fn endpoint(&self, hc: &Path) -> Result<crate::Endpoint, crate::endpoint::EndpointError> {
        match self {
            Target::Local => crate::Endpoint::from_env(),
            Target::Remote(name) => Ok(crate::Endpoint::Machine {
                hc: hc.to_path_buf(),
                name: name.clone(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Machine {
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub why: Option<String>,
    /// How hc reaches it: an ssh target, or with `via` a command that runs a shell line there,
    /// given as its last argument.
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub via: bool,
    /// The hc session there that hc reaches (none: its default).
    #[serde(default)]
    pub session: Option<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SelectError {
    #[error("{0:?} needs a machine name after \"!\"")]
    EmptyExclusion(String),
    #[error("unknown machine {0:?}; see hc machine ls")]
    Unknown(String),
    #[error("machine {name:?} is {state}{}", why.as_ref().map(|why| format!(": {why}")).unwrap_or_default())]
    NotConnected {
        name: String,
        state: String,
        why: Option<String>,
    },
    #[error("no machine selected")]
    Nothing,
    #[error("{0}")]
    Hc(String),
}

struct Selectors {
    wanted: Vec<String>,
    left_out: Vec<String>,
}

fn parse(selectors: &[String]) -> Result<Selectors, SelectError> {
    let mut parsed = Selectors {
        wanted: Vec::new(),
        left_out: Vec::new(),
    };
    for name in selectors
        .iter()
        .flat_map(|selector| selector.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        match name.strip_prefix('!') {
            Some("") => return Err(SelectError::EmptyExclusion(name.to_string())),
            Some(out) => parsed.left_out.push(out.to_string()),
            None => parsed.wanted.push(name.to_string()),
        }
    }
    Ok(parsed)
}

/// Whether [`select`] needs the machine list: when `selectors` name a machine other than `local`
/// or only leave machines out.
pub fn needs_machines(selectors: &[String]) -> Result<bool, SelectError> {
    let parsed = parse(selectors)?;
    let only_left_out = parsed.wanted.is_empty() && !parsed.left_out.is_empty();
    Ok(only_left_out
        || parsed
            .wanted
            .iter()
            .chain(&parsed.left_out)
            .any(|name| name != LOCAL))
}

/// The machines `selectors` come to, in the order named, given the machines hc knows.
pub fn select(selectors: &[String], machines: &[Machine]) -> Result<Vec<Target>, SelectError> {
    let parsed = parse(selectors)?;
    let known = |name: &str| name == LOCAL || machines.iter().any(|m| m.name == name);
    if let Some(out) = parsed.left_out.iter().find(|name| !known(name)) {
        return Err(SelectError::Unknown(out.clone()));
    }
    let wanted = if !parsed.wanted.is_empty() {
        parsed.wanted
    } else if parsed.left_out.is_empty() {
        vec![LOCAL.to_string()]
    } else {
        std::iter::once(LOCAL.to_string())
            .chain(
                machines
                    .iter()
                    .filter(|machine| machine.state == "connected")
                    .map(|machine| machine.name.clone()),
            )
            .collect()
    };
    let mut chosen: Vec<String> = Vec::new();
    for name in wanted {
        if parsed.left_out.contains(&name) || chosen.contains(&name) {
            continue;
        }
        if name != LOCAL {
            let machine = machines
                .iter()
                .find(|machine| machine.name == name)
                .ok_or_else(|| SelectError::Unknown(name.clone()))?;
            if machine.state != "connected" {
                return Err(SelectError::NotConnected {
                    name: machine.name.clone(),
                    state: machine.state.clone(),
                    why: machine.why.clone(),
                });
            }
        }
        chosen.push(name);
    }
    if chosen.is_empty() {
        return Err(SelectError::Nothing);
    }
    Ok(chosen
        .into_iter()
        .map(|name| {
            if name == LOCAL {
                Target::Local
            } else {
                Target::Remote(name)
            }
        })
        .collect())
}

/// `$HC_INBOX_HC`, else `hc`.
pub fn hc_program() -> PathBuf {
    std::env::var_os(HC_ENV)
        .filter(|path| !path.is_empty())
        .map_or_else(|| PathBuf::from("hc"), PathBuf::from)
}

/// The machines `hc machine ls --json` lists.
pub fn machines(hc: &Path) -> Result<Vec<Machine>, SelectError> {
    #[derive(Deserialize)]
    struct Listing {
        #[serde(default)]
        machines: Vec<Machine>,
    }
    let output = Command::new(hc)
        .args(["machine", "ls", "--json"])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| SelectError::Hc(format!("cannot run {}: {err}", hc.display())))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SelectError::Hc(format!(
            "hc machine ls failed: {}",
            stderr.trim()
        )));
    }
    let listing: Listing = serde_json::from_slice(&output.stdout)
        .map_err(|err| SelectError::Hc(format!("unreadable hc machine ls output: {err}")))?;
    Ok(listing.machines)
}

/// The machines `selectors` come to, asking `hc` for its machines only when one is named.
pub fn resolve(hc: &Path, selectors: &[String]) -> Result<Vec<Target>, SelectError> {
    let listed = if needs_machines(selectors)? {
        machines(hc)?
    } else {
        Vec::new()
    };
    select(selectors, &listed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, state: &str) -> Machine {
        Machine {
            name: name.into(),
            state: state.into(),
            why: (state != "connected").then(|| "ssh timed out".into()),
            target: Some(name.into()),
            via: false,
            session: None,
        }
    }

    fn on(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn local_by_default() {
        assert_eq!(select(&[], &[]), Ok(vec![Target::Local]));
        assert_eq!(select(&on(&["local"]), &[]), Ok(vec![Target::Local]));
        assert!(!needs_machines(&on(&["local", "!local,"])).unwrap());
        assert!(!needs_machines(&on(&[])).unwrap());
    }

    #[test]
    fn picks_connected_machines_once_each() {
        let machines = [machine("d7l", "connected"), machine("vps", "connected")];
        let d7l = Target::Remote("d7l".into());
        assert_eq!(select(&on(&["d7l"]), &machines), Ok(vec![d7l.clone()]));
        assert_eq!(
            select(&on(&[" d7l , d7l"]), &machines),
            Ok(vec![d7l.clone()])
        );
        assert_eq!(
            select(&on(&["local,d7l", "!local"]), &machines),
            Ok(vec![d7l.clone()])
        );
        assert_eq!(
            select(&on(&["local", "vps,d7l"]), &machines),
            Ok(vec![Target::Local, Target::Remote("vps".into()), d7l])
        );
        assert!(needs_machines(&on(&["d7l"])).unwrap());
    }

    #[test]
    fn leaving_out_alone_starts_from_every_connected_machine() {
        let machines = [
            machine("d7l", "connected"),
            machine("vps", "connected"),
            machine("wsl", "unreachable"),
        ];
        assert!(needs_machines(&on(&["!local"])).unwrap());
        assert_eq!(
            select(&on(&["!local"]), &machines),
            Ok(vec![
                Target::Remote("d7l".into()),
                Target::Remote("vps".into())
            ])
        );
        assert_eq!(
            select(&on(&["!vps"]), &machines),
            Ok(vec![Target::Local, Target::Remote("d7l".into())])
        );
        assert_eq!(
            select(&on(&["!local", "!d7l,!vps"]), &machines),
            Err(SelectError::Nothing)
        );
    }

    #[test]
    fn refuses_what_is_not_one_reachable_machine() {
        let machines = [machine("d7l", "connected"), machine("wsl", "unreachable")];
        assert_eq!(
            select(&on(&["nope"]), &machines),
            Err(SelectError::Unknown("nope".into()))
        );
        assert_eq!(
            select(&on(&["!nope"]), &machines),
            Err(SelectError::Unknown("nope".into()))
        );
        assert_eq!(
            select(&on(&["!"]), &machines),
            Err(SelectError::EmptyExclusion("!".into()))
        );
        assert_eq!(
            select(&on(&["wsl"]), &machines).unwrap_err().to_string(),
            "machine \"wsl\" is unreachable: ssh timed out"
        );
        assert_eq!(
            select(&on(&["local", "!local"]), &machines),
            Err(SelectError::Nothing)
        );
    }
}
