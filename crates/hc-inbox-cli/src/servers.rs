//! The servers `--on` selects: this machine's by default, others through `hc exec`. A command
//! on one message finds the server that has it; `list` and `watch` take every server's.

use std::thread;

use anyhow::{Result, anyhow, bail};
use hc_inbox_proto::client::blocking::Client;
use hc_inbox_proto::machine::{self, Target};
use hc_inbox_proto::{ListQuery, Message};
use serde::Serialize;

pub struct Server {
    /// `local`, or the machine's name.
    pub machine: String,
    pub remote: bool,
    pub client: Client,
}

pub fn connect(on: &[String]) -> Result<Vec<Server>> {
    let hc = machine::hc_program();
    machine::resolve(&hc, on)?
        .into_iter()
        .map(|target| {
            let endpoint = target.endpoint(&hc)?;
            let client = Client::new(endpoint.clone())
                .map_err(|source| anyhow!("cannot start a client for {endpoint}: {source}"))?;
            Ok(Server {
                machine: target.name().to_string(),
                remote: matches!(target, Target::Remote(_)),
                client,
            })
        })
        .collect()
}

fn names(servers: &[Server]) -> String {
    servers
        .iter()
        .map(|server| server.machine.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The one server, for a command that makes something new on it.
pub fn only<'a>(servers: &'a [Server], command: &str) -> Result<&'a Server> {
    match servers {
        [server] => Ok(server),
        _ => bail!(
            "{command} works on one machine, and --on selects {}",
            names(servers)
        ),
    }
}

/// The server that has message `id`, asking each when there are several.
pub fn find<'a>(servers: &'a [Server], id: &str) -> Result<&'a Server> {
    if let [server] = servers {
        return Ok(server);
    }
    let found = on_each(servers, |client| match client.get(id) {
        Ok(_) => Ok(true),
        Err(err) if err.status() == Some(404) => Ok(false),
        Err(err) => Err(err),
    })?;
    let mut holders = servers.iter().zip(found).filter(|(_, has)| *has);
    match (holders.next(), holders.next()) {
        (Some((server, _)), None) => Ok(server),
        (None, _) => bail!("no message {id} on {}", names(servers)),
        (Some(_), Some(_)) => bail!("{id} is on more than one of {}", names(servers)),
    }
}

/// Every server's messages, the most recently updated first, at most the query's limit in
/// all, each with the machine it is on.
pub fn list(servers: &[Server], query: &ListQuery) -> Result<Vec<(String, Message)>> {
    let lists = on_each(servers, |client| client.list(query))?;
    let mut merged: Vec<(String, Message)> = servers
        .iter()
        .zip(lists)
        .flat_map(|(server, messages)| {
            messages
                .into_iter()
                .map(|message| (server.machine.clone(), message))
        })
        .collect();
    merged.sort_by_key(|(_, message)| std::cmp::Reverse(message.updated));
    merged.truncate(query.limit.unwrap_or(ListQuery::DEFAULT_LIMIT));
    Ok(merged)
}

/// `call` on every server at once, the results in the servers' order; the first error, named
/// after its machine, fails them all.
fn on_each<T: Send>(
    servers: &[Server],
    call: impl Fn(&Client) -> hc_inbox_proto::client::Result<T> + Sync,
) -> Result<Vec<T>> {
    thread::scope(|scope| {
        let handles: Vec<_> = servers
            .iter()
            .map(|server| scope.spawn(|| call(&server.client)))
            .collect();
        servers
            .iter()
            .zip(handles)
            .map(|(server, handle)| {
                handle
                    .join()
                    .map_err(|_| anyhow!("the request to {} panicked", server.machine))?
                    .map_err(|err| anyhow!(err).context(format!("on {}", server.machine)))
            })
            .collect()
    })
}

/// A value with the machine it came from, as JSON: `machine` first, then the value's fields.
#[derive(Serialize)]
pub struct OnMachine<'a, T> {
    pub machine: &'a str,
    #[serde(flatten)]
    pub value: &'a T,
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_inbox_proto::Payload;

    #[test]
    fn on_machine_puts_the_machine_first_and_keeps_every_digit() {
        let mut message: Message = serde_json::from_value(serde_json::json!({
            "id": "msg_1", "version": 1, "status": "new", "source": "cli", "title": "t",
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap();
        message.payload = Some(Payload::from_json(r#"{"n":12345678901234567890.5}"#).unwrap());
        let json = serde_json::to_string(&OnMachine {
            machine: "d7l",
            value: &message,
        })
        .unwrap();
        assert!(
            json.starts_with(r#"{"machine":"d7l","id":"msg_1""#),
            "{json}"
        );
        assert!(json.contains("12345678901234567890.5"), "{json}");
    }
}
