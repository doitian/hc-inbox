use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use hc_inbox_proto::client::blocking::NextEvent;
use hc_inbox_proto::client::{self, blocking};
use hc_inbox_proto::{Address, EventName, EventsFilter, EventsQuery, Status};

const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(10);

/// Which events to print, delegated to `/v1/events` and also checked client-side for older servers.
#[derive(Debug, Default)]
pub struct Filter {
    pub status: Option<Status>,
    pub subscriber: Option<Address>,
    pub source: Option<String>,
    pub message: Option<String>,
    pub events: Vec<EventName>,
}

impl Filter {
    fn to_query(&self, after: u64) -> EventsQuery {
        let events = (!self.events.is_empty()).then(|| {
            self.events
                .iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
                .join(",")
        });
        EventsQuery {
            after: Some(after),
            status: self.status,
            subscriber: self.subscriber.as_ref().map(ToString::to_string),
            source: self.source.clone(),
            message: self.message.clone(),
            events,
            omit_payload: false,
        }
    }

    fn local_filter(&self) -> EventsFilter {
        EventsFilter {
            status: self.status,
            subscriber: self.subscriber.clone(),
            source: self.source.clone(),
            message: self.message.clone(),
            events: (!self.events.is_empty()).then(|| self.events.clone()),
            omit_payload: false,
        }
    }
}

fn finish_timeout(count: Option<usize>) -> Result<()> {
    if count.is_some() {
        bail!("timed out waiting for events");
    }
    Ok(())
}

/// Prints each matching event as one JSON line, from the event after `after` (by default the
/// next one), until `count` events are printed or `timeout` elapses. Once connected, a stream
/// the server ends is resumed after the last event seen, so none are skipped.
pub fn run(
    client: &blocking::Client,
    filter: &Filter,
    after: Option<u64>,
    count: Option<usize>,
    timeout: Option<Duration>,
    out: &mut impl Write,
) -> Result<()> {
    let deadline = timeout.map(|duration| Instant::now() + duration);
    let mut last = match after {
        Some(after) => after,
        None => client.health()?.last_seq,
    };
    let mut printed = 0;
    if count == Some(0) {
        return Ok(());
    }
    let local = filter.local_filter();
    let mut retry = FIRST_RETRY;
    let mut connected = false;
    loop {
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return finish_timeout(count);
        }
        let query = filter.to_query(last);
        match client.events_with_deadline(&query, deadline) {
            Ok(Some(mut events)) => {
                connected = true;
                retry = FIRST_RETRY;
                loop {
                    let event = match events.next_until(deadline) {
                        NextEvent::Event(Ok(event)) => event,
                        NextEvent::Event(Err(err @ client::Error::Decode(_))) => {
                            return Err(err.into());
                        }
                        NextEvent::Event(Err(err)) => {
                            eprintln!("hc-inbox-cli: the event stream broke ({err}); reconnecting");
                            break;
                        }
                        NextEvent::End => break,
                        NextEvent::TimedOut => return finish_timeout(count),
                    };
                    last = event.seq;
                    if !local.matches(&event) {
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
            Ok(None) => return finish_timeout(count),
            Err(err) if !connected => return Err(err.into()),
            Err(err @ (client::Error::Api { .. } | client::Error::Endpoint(_))) => {
                return Err(err.into());
            }
            Err(err) if retry == FIRST_RETRY => {
                eprintln!("hc-inbox-cli: {err}; reconnecting");
            }
            Err(_) => {}
        }
        let sleep_for = match deadline {
            Some(at) => {
                let remaining = at.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return finish_timeout(count);
                }
                retry.min(remaining)
            }
            None => retry,
        };
        std::thread::sleep(sleep_for);
        retry = (retry * 2).min(LAST_RETRY);
    }
}
