//! Which machine's server a job goes to. hc names a terminal on another machine `d7l/t3`, and
//! the agent list keeps that name (a bot there is `bot:d7l/triage`), so the machine is part of
//! each recipient until the job leaves: then it picks the server, and the address loses it, as
//! that server names its own terminals and bots without one.

use std::collections::BTreeSet;

use hc_inbox_proto::machine::LOCAL;
use hc_inbox_proto::{Address, Op};

use crate::worker::{Job, Request};

/// The machine named at the front of `address`, when it is one of `machines`, and the address
/// without it.
pub fn split(address: &Address, machines: &[String]) -> (Option<String>, Address) {
    if let Some((machine, rest)) = address
        .address
        .as_deref()
        .and_then(|address| address.split_once('/'))
        && machine != LOCAL
        && machines.iter().any(|m| m == machine)
    {
        let mut bare = address.clone();
        bare.address = Some(rest.to_string());
        return (Some(machine.to_string()), bare);
    }
    (None, address.clone())
}

/// The machine `job` goes to and the job with its addresses as that machine names them.
/// `machine_of` gives a message's machine. A change to a message goes to its machine, where an
/// address without one is; a chat goes to its recipients' machine, where one without a machine
/// is on `home`. A recipient on another machine than the rest is refused.
pub fn route(
    mut job: Job,
    machines: &[String],
    home: &str,
    machine_of: impl Fn(&str) -> String,
) -> Result<(String, Job), String> {
    let fixed = (!job.id.is_empty()).then(|| machine_of(&job.id));
    let mut named = BTreeSet::new();
    let unqualified = if fixed.is_some() { None } else { Some(home) };
    let mut strip = |address: &mut Address| {
        let (machine, bare) = split(address, machines);
        if let Some(machine) = machine.or_else(|| unqualified.map(str::to_string)) {
            named.insert(machine);
        }
        *address = bare;
    };
    match &mut job.request {
        Request::Send { to, .. } => to.iter_mut().for_each(&mut strip),
        Request::Patch(patch) => {
            for op in &mut patch.ops {
                if let Op::AddSubscriber(address) | Op::RemoveSubscriber(address) = op {
                    strip(address);
                }
            }
        }
        Request::Answer(_) | Request::Dismiss { .. } | Request::Reply { .. } => {}
    }
    let machine = match (fixed, named.len()) {
        (Some(machine), _) => {
            if let Some(other) = named.iter().find(|named| **named != machine) {
                return Err(format!(
                    "the message is on {machine}, so it can't go to an agent on {other}"
                ));
            }
            machine
        }
        (None, 0) => home.to_string(),
        (None, 1) => named.into_iter().next().unwrap_or_default(),
        (None, _) => {
            let names: Vec<String> = named.into_iter().collect();
            return Err(format!(
                "the recipients are on {}; send to one machine's agents at a time",
                names.join(" and ")
            ));
        }
    };
    Ok((machine, job))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_inbox_proto::{PatchRequest, PublishRequest};

    fn machines() -> Vec<String> {
        vec!["local".into(), "d7l".into(), "vps".into()]
    }

    fn send(to: &[&str]) -> Job {
        Job {
            ticket: None,
            id: String::new(),
            label: "Sent".into(),
            request: Request::Send {
                token: 1,
                message: Box::new(PublishRequest::default()),
                to: to.iter().map(|a| a.parse().unwrap()).collect(),
                published: None,
            },
        }
    }

    fn sent_to(job: &Job) -> Vec<String> {
        match &job.request {
            Request::Send { to, .. } => to.iter().map(ToString::to_string).collect(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn split_takes_off_a_followed_machine_only() {
        let (machine, bare) = split(&"bot:d7l/triage".parse().unwrap(), &machines());
        assert_eq!(machine.as_deref(), Some("d7l"));
        assert_eq!(bare.to_string(), "bot:triage");
        let (machine, bare) = split(&"hc:other/t1".parse().unwrap(), &machines());
        assert_eq!(machine, None);
        assert_eq!(bare.to_string(), "hc:other/t1");
    }

    #[test]
    fn a_chat_goes_to_its_recipients_machine() {
        let home = |_: &str| unreachable!("a send has no message yet");
        let (machine, job) = route(
            send(&["hc:d7l/t3", "bot:d7l/x"]),
            &machines(),
            "local",
            home,
        )
        .unwrap();
        assert_eq!(machine, "d7l");
        assert_eq!(sent_to(&job), ["hc:t3", "bot:x"]);
        let (machine, _) = route(send(&["hc:t1"]), &machines(), "local", home).unwrap();
        assert_eq!(machine, "local");
        let err = route(
            send(&["hc:d7l/t3", "hc:vps/t1"]),
            &machines(),
            "local",
            home,
        )
        .unwrap_err();
        assert!(err.contains("d7l and vps"), "{err}");
        let err = route(send(&["hc:t3", "hc:d7l/t4"]), &machines(), "local", home).unwrap_err();
        assert!(err.contains("d7l and local"), "{err}");
    }

    #[test]
    fn a_change_goes_to_its_message_machine() {
        let forward = |to: &str| Job {
            ticket: None,
            id: "msg_1".into(),
            label: "Forwarded".into(),
            request: Request::Patch(PatchRequest {
                if_version: 1,
                ops: vec![Op::AddSubscriber(to.parse().unwrap())],
            }),
        };
        let on_d7l = |_: &str| "d7l".to_string();
        let (machine, job) = route(forward("hc:d7l/t3"), &machines(), "local", on_d7l).unwrap();
        assert_eq!(machine, "d7l");
        let Request::Patch(patch) = job.request else {
            panic!()
        };
        assert_eq!(patch.ops, [Op::AddSubscriber("hc:t3".parse().unwrap())]);
        assert!(route(forward("hc:t3"), &machines(), "local", on_d7l).is_ok());
        let err = route(forward("hc:vps/t3"), &machines(), "local", on_d7l).unwrap_err();
        assert!(err.contains("on d7l"), "{err}");
    }
}
