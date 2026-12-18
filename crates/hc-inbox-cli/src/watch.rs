use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use hc_inbox_proto::client::{self, blocking};
use hc_inbox_proto::{Address, Event, Status};

const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(10);

/// Which events to print, judged by the message after the change.
#[derive(Debug, Default)]
pub struct Filter {
    pub status: Option<Status>,
    pub subscriber: Option<Address>,
    pub source: Option<String>,
    pub message: Option<String>,
}

impl Filter {
    pub fn matches(&self, event: &Event) -> bool {
        let message = &event.message;
        self.status.is_none_or(|status| message.status == status)
            && self
                .subscriber
                .as_ref()
                .is_none_or(|subscriber| message.has_subscriber(subscriber))
            && self
                .source
                .as_ref()
                .is_none_or(|source| &message.source == source)
            && self.message.as_ref().is_none_or(|id| &message.id == id)
    }
}

/// Prints each matching event as one JSON line, from the event after `after` (by default the
/// next one), until `count` events are printed. Once connected, a stream the server ends is
/// resumed after the last event seen, so none are skipped.
pub fn run(
    client: &blocking::Client,
    filter: &Filter,
    after: Option<u64>,
    count: Option<usize>,
    out: &mut impl Write,
) -> Result<()> {
    let mut last = match after {
        Some(after) => after,
        None => client.health()?.last_seq,
    };
    let mut printed = 0;
    if count == Some(0) {
        return Ok(());
    }
    let mut retry = FIRST_RETRY;
    let mut connected = false;
    loop {
        match client.events(Some(last)) {
            Ok(events) => {
                connected = true;
                retry = FIRST_RETRY;
                for event in events {
                    let event = match event {
                        Ok(event) => event,
                        Err(err @ client::Error::Decode(_)) => return Err(err.into()),
                        Err(err) => {
                            eprintln!("hc-inbox-cli: the event stream broke ({err}); reconnecting");
                            break;
                        }
                    };
                    last = event.seq;
                    if !filter.matches(&event) {
                        continue;
                    }
                    serde_json::to_writer(&mut *out, &event)?;
                    writeln!(out)?;
                    out.flush()?;
                    printed += 1;
                    if Some(printed) == count {
                        return Ok(());
                    }
                }
            }
            Err(err) if !connected => return Err(err.into()),
            Err(err @ (client::Error::Api { .. } | client::Error::Endpoint(_))) => {
                return Err(err.into());
            }
            Err(err) if retry == FIRST_RETRY => {
                eprintln!("hc-inbox-cli: {err}; reconnecting");
            }
            Err(_) => {}
        }
        std::thread::sleep(retry);
        retry = (retry * 2).min(LAST_RETRY);
    }
}
