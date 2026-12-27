use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
#[cfg(unix)]
use std::fs::Permissions;
use std::ops::Bound;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context as _;
use hc_inbox_proto::{
    Address, AddressKind, Answer, AnswerRequest, Counts, Event, EventBody, HistoryEntry,
    HistoryEvent, LinearIssue, ListQuery, Message, Op, PublishRequest, Reply, ReplyRequest,
    Resolution, Status,
};
use jiff::Timestamp;
use redb::backends::FileBackend;
use redb::{Builder, Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use ulid::Ulid;

use crate::forward::{self, Rule};
use crate::purge::Retention;

/// 2 renamed a message's `recipients` to `subscribers`.
const SCHEMA_VERSION: u64 = 2;

const MESSAGES: TableDefinition<&str, &[u8]> = TableDefinition::new("messages");
/// (status, updated in ns, id), so a status lists in update order without loading messages.
const BY_STATUS: TableDefinition<(&str, i128, &str), ()> = TableDefinition::new("by_status");
const EVENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("events");
/// Publish idempotency key → message id.
const IDEMPOTENCY: TableDefinition<&str, &str> = TableDefinition::new("idempotency");
/// Feed name → checkpoint.
const FEEDS: TableDefinition<&str, &str> = TableDefinition::new("feeds");
/// (feed name, item id) → message id, so a feed's replays are dropped.
const FEED_ITEMS: TableDefinition<(&str, &str), &str> = TableDefinition::new("feed_items");
/// Sequence number → [`Delivery`], so deliveries to one address keep their order.
const DELIVERIES: TableDefinition<u64, &[u8]> = TableDefinition::new("deliveries");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
/// Message id → [`LinearRecord`] JSON.
const LINEAR_TICKETS: TableDefinition<&str, &[u8]> = TableDefinition::new("linear_tickets");
/// Linear issue id → message id.
const LINEAR_BY_ISSUE: TableDefinition<&str, &str> = TableDefinition::new("linear_by_issue");

const META_SCHEMA: &str = "schema_version";
/// The sequence number of the last event, kept once a purge removes events, so a sequence number is never reused.
const META_LAST_EVENT: &str = "last_event_seq";
/// When the last purge ran, in Unix seconds.
const META_LAST_PURGE: &str = "last_purge";

pub const MAX_LIST_LIMIT: usize = 1000;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("no message {0}")]
    NotFound(String),
    #[error("if_version {expected} is stale: the message is at version {}", current.version)]
    Conflict {
        expected: u64,
        current: Box<Message>,
    },
    #[error("the idempotency key {key:?} published {id}, which has been purged")]
    Purged { key: String, id: String },
    #[error("{0}")]
    Invalid(String),
    #[error("database: {0}")]
    Db(#[from] redb::Error),
    #[error("stored data: {0}")]
    Data(#[from] serde_json::Error),
}

macro_rules! from_redb {
    ($($error:ty),*) => {
        $(impl From<$error> for StoreError {
            fn from(err: $error) -> Self {
                StoreError::Db(err.into())
            }
        })*
    };
}

from_redb!(
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

/// A message or a reply waiting to reach one address.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    #[serde(skip)]
    pub seq: u64,
    pub message: String,
    pub to: Address,
    #[serde(default)]
    pub reply: bool,
    /// The exact JSON text to deliver, so a retry sends the same thing.
    pub body: String,
    /// Attempts made so far.
    #[serde(default)]
    pub attempt: u32,
    /// When to try next.
    pub due: Timestamp,
}

/// How one delivery attempt went.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Delivered,
    Failed {
        error: String,
        /// `None` gives the delivery up.
        retry_at: Option<Timestamp>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearRecord {
    pub issue: LinearIssue,
    pub team_id: String,
    #[serde(default)]
    pub questions: BTreeMap<String, String>,
    #[serde(default)]
    pub documents: Vec<(String, String)>,
}

/// What a change records: its history event and what it sends.
struct Change {
    event: HistoryEvent,
    send: Send,
}

enum Send {
    Nothing,
    Forward {
        to: Vec<Address>,
        note: Option<String>,
    },
    Reply {
        reply: Box<Reply>,
        /// Whether the message's sender is sent it, as its subscribers are.
        to_sender: bool,
    },
}

/// Committed sequence cursor and live counts, broadcast atomically to health and event watchers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreState {
    pub last_seq: u64,
    pub counts: Counts,
}

/// The message database. Every change is one write transaction that stores the message, its
/// status index entry and the event recording it, so the event log never disagrees with the
/// messages.
pub struct Store {
    db: Database,
    write_state: Mutex<StoreState>,
    state: watch::Sender<StoreState>,
    deliveries: watch::Sender<u64>,
    #[cfg(test)]
    events_reads: AtomicUsize,
    now: fn() -> Timestamp,
    rules: Vec<Rule>,
}

impl Store {
    /// Fails while another process holds the database. The file is owner-only (0600) and
    /// missing folders are created 0700, since it holds every message in the clear. On Windows
    /// both inherit the access list of the folder they are in.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            crate::create_private_dir(dir)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        #[cfg(unix)]
        file.set_permissions(Permissions::from_mode(0o600))
            .with_context(|| format!("chmod {}", path.display()))?;
        let db = FileBackend::new(file)
            .and_then(|backend| Builder::new().create_with_backend(backend))
            .with_context(|| format!("open {}", path.display()))?;
        let initial = init(&db).with_context(|| format!("initialize {}", path.display()))?;
        Ok(Self {
            db,
            write_state: Mutex::new(initial),
            state: watch::Sender::new(initial),
            deliveries: watch::Sender::new(0),
            #[cfg(test)]
            events_reads: AtomicUsize::new(0),
            now: Timestamp::now,
            rules: Vec::new(),
        })
    }

    /// The forward rules that route each new message.
    pub fn set_rules(&mut self, rules: Vec<Rule>) {
        self.rules = rules;
    }

    /// Follows the store's committed sequence number and live counts.
    pub fn subscribe(&self) -> watch::Receiver<StoreState> {
        self.state.subscribe()
    }

    /// Follows the counter bumped whenever new deliveries are queued.
    pub fn subscribe_deliveries(&self) -> watch::Receiver<u64> {
        self.deliveries.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn events_reads(&self) -> usize {
        self.events_reads.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> StoreState {
        *self.state.borrow()
    }

    pub fn last_seq(&self) -> u64 {
        self.state.borrow().last_seq
    }

    /// Returns the message and whether it was created; a known idempotency key returns the
    /// message it created before.
    pub fn publish(&self, request: PublishRequest) -> Result<(Message, bool)> {
        if request.idempotency_key.as_deref() == Some("") {
            return Err(StoreError::Invalid("the idempotency key is empty".into()));
        }
        let key = request.idempotency_key.clone();
        let (message, entries) = self.new_message(request)?;

        let txn = self.db.begin_write()?;
        if let Some(key) = &key {
            let existing = {
                let keys = txn.open_table(IDEMPOTENCY)?;
                keys.get(key.as_str())?.map(|id| id.value().to_string())
            };
            if let Some(id) = existing {
                let messages = txn.open_table(MESSAGES)?;
                let message = read_message(&messages, &id)?.ok_or_else(|| StoreError::Purged {
                    key: key.clone(),
                    id,
                })?;
                return Ok((message, false));
            }
            txn.open_table(IDEMPOTENCY)?
                .insert(key.as_str(), message.id.as_str())?;
        }
        let deliveries = message_deliveries(&message, &message.subscribers)?;
        self.commit(txn, None, &message, entries, deliveries)?;
        Ok((message, true))
    }

    /// Stores a feed item's message, its item id and the feed's new checkpoint in one
    /// transaction. An item id the feed delivered before is a replay: only the checkpoint is
    /// stored, and the result is `None`.
    pub fn publish_feed_item(
        &self,
        feed: &str,
        item_id: Option<&str>,
        checkpoint: Option<&str>,
        request: PublishRequest,
    ) -> Result<Option<Message>> {
        let (message, entries) = self.new_message(request)?;
        let txn = self.db.begin_write()?;
        if let Some(checkpoint) = checkpoint {
            txn.open_table(FEEDS)?.insert(feed, checkpoint)?;
        }
        if let Some(item_id) = item_id {
            let mut items = txn.open_table(FEED_ITEMS)?;
            if items.get((feed, item_id))?.is_some() {
                drop(items);
                txn.commit()?;
                return Ok(None);
            }
            items.insert((feed, item_id), message.id.as_str())?;
        }
        let deliveries = message_deliveries(&message, &message.subscribers)?;
        self.commit(txn, None, &message, entries, deliveries)?;
        Ok(Some(message))
    }

    pub fn feed_checkpoint(&self, feed: &str) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let feeds = txn.open_table(FEEDS)?;
        Ok(feeds.get(feed)?.map(|value| value.value().to_string()))
    }

    pub fn is_feed_item_seen(&self, feed: &str, item_id: Option<&str>) -> Result<bool> {
        let Some(item_id) = item_id else {
            return Ok(false);
        };
        let txn = self.db.begin_read()?;
        let items = txn.open_table(FEED_ITEMS)?;
        Ok(items.get((feed, item_id))?.is_some())
    }

    pub fn record_feed_item_seen(
        &self,
        feed: &str,
        item_id: Option<&str>,
        checkpoint: Option<&str>,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        if let Some(checkpoint) = checkpoint {
            txn.open_table(FEEDS)?.insert(feed, checkpoint)?;
        }
        if let Some(item_id) = item_id {
            txn.open_table(FEED_ITEMS)?.insert((feed, item_id), "")?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn linear_record(&self, id: &str) -> Result<Option<LinearRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(LINEAR_TICKETS)?;
        read_linear(&table, id)
    }

    pub fn linear_by_issue(&self, issue_id: &str) -> Result<Option<(String, LinearRecord)>> {
        let txn = self.db.begin_read()?;
        let by_issue = txn.open_table(LINEAR_BY_ISSUE)?;
        let Some(id) = by_issue.get(issue_id)?.map(|v| v.value().to_string()) else {
            return Ok(None);
        };
        let tickets = txn.open_table(LINEAR_TICKETS)?;
        Ok(read_linear(&tickets, &id)?.map(|record| (id, record)))
    }

    pub fn save_linear(
        &self,
        id: &str,
        if_version: Option<u64>,
        record: LinearRecord,
    ) -> Result<Message> {
        let txn = self.db.begin_write()?;
        let current = {
            let messages = txn.open_table(MESSAGES)?;
            read_message(&messages, id)?.ok_or_else(|| StoreError::NotFound(id.to_string()))?
        };
        if let Some(expected) = if_version
            && expected != current.version
        {
            return Err(StoreError::Conflict {
                expected,
                current: Box::new(current),
            });
        }
        txn.open_table(LINEAR_TICKETS)?
            .insert(id, serde_json::to_vec(&record)?.as_slice())?;
        txn.open_table(LINEAR_BY_ISSUE)?
            .insert(record.issue.id.as_str(), id)?;

        if current.linear.as_ref() == Some(&record.issue) {
            txn.commit()?;
            return Ok(current);
        }

        let newly_linked =
            record.issue.linked && !current.linear.as_ref().is_some_and(|l| l.linked);
        let mut next = current.clone();
        next.version += 1;
        next.updated = (self.now)().max(current.updated);
        next.linear = Some(record.issue.clone());
        let entry = HistoryEntry {
            at: next.updated,
            version: next.version,
            event: HistoryEvent::Linear {
                issue: record.issue.clone(),
            },
        };
        next.history.push(entry.clone());
        let deliveries = if newly_linked && next.notify_on_linear {
            let reply = Reply {
                in_reply_to: next.id.clone(),
                from: Address::user(),
                original_sender: next.sender.clone(),
                resolution: None,
                answers: Vec::new(),
                text: Some(format!(
                    "Tracked in Linear as {}: {}",
                    record.issue.identifier, record.issue.url
                )),
                linear: Some(record.issue),
                reply_to: reply_command(&next.id),
            };
            reply_deliveries(&next, &reply, true)?
        } else {
            Vec::new()
        };
        self.commit(txn, Some(&current), &next, vec![entry], deliveries)?;
        Ok(next)
    }

    pub fn complete_linear(
        &self,
        id: &str,
        answers: Vec<Answer>,
        review_notes: Option<String>,
        request_changes: bool,
    ) -> Result<Option<Message>> {
        if request_changes {
            if !answers.is_empty() {
                self.answer(
                    id,
                    AnswerRequest {
                        if_version: None,
                        answers,
                        done: false,
                        dismiss: false,
                    },
                )?;
            }
            if let Some(notes) = review_notes {
                self.reply(
                    id,
                    ReplyRequest {
                        from: None,
                        text: Some(notes),
                        answers: Vec::new(),
                    },
                )?;
            }
            let Some(mut record) = self.linear_record(id)? else {
                return Ok(None);
            };
            record.issue.linked = false;
            return self.save_linear(id, None, record).map(Some);
        }

        if let Some(notes) = review_notes {
            self.reply(
                id,
                ReplyRequest {
                    from: None,
                    text: Some(notes),
                    answers: Vec::new(),
                },
            )?;
        }

        let txn = self.db.begin_write()?;
        let Some(current) = read_message(&txn.open_table(MESSAGES)?, id)? else {
            return Ok(None);
        };
        let Some(mut record) = read_linear(&txn.open_table(LINEAR_TICKETS)?, id)? else {
            return Ok(None);
        };
        if !record.issue.linked || current.status == Status::Done {
            return Ok(Some(current));
        }
        record.issue.linked = false;
        txn.open_table(LINEAR_TICKETS)?
            .insert(id, serde_json::to_vec(&record)?.as_slice())?;

        let mut next = current.clone();
        next.record_answers(&answers).map_err(StoreError::Invalid)?;
        next.status = Status::Done;
        next.resolution = Some(Resolution::Answered);
        next.linear = Some(record.issue.clone());
        next.version += 1;
        next.updated = (self.now)().max(current.updated);

        let changes = vec![
            HistoryEntry {
                at: next.updated,
                version: next.version,
                event: HistoryEvent::Linear {
                    issue: record.issue.clone(),
                },
            },
            HistoryEntry {
                at: next.updated,
                version: next.version,
                event: HistoryEvent::Answered {
                    answers,
                    done: true,
                    dismissed: false,
                },
            },
        ];
        next.history.extend(changes.iter().cloned());
        let reply = Reply {
            in_reply_to: next.id.clone(),
            from: Address::user(),
            original_sender: next.sender.clone(),
            resolution: Some(Resolution::Answered),
            answers: next.answers.clone(),
            text: None,
            linear: Some(record.issue),
            reply_to: reply_command(&next.id),
        };
        let deliveries =
            reply_deliveries(&next, &reply, next.sender_awaits() || next.notify_on_linear)?;
        self.commit(txn, Some(&current), &next, changes, deliveries)?;
        Ok(Some(next))
    }

    pub fn cancel_linear(&self, id: &str) -> Result<Option<Message>> {
        let txn = self.db.begin_write()?;
        let Some(current) = read_message(&txn.open_table(MESSAGES)?, id)? else {
            return Ok(None);
        };
        let Some(mut record) = read_linear(&txn.open_table(LINEAR_TICKETS)?, id)? else {
            return Ok(None);
        };
        if !record.issue.linked || current.status == Status::Done {
            return Ok(Some(current));
        }
        record.issue.linked = false;
        txn.open_table(LINEAR_TICKETS)?
            .insert(id, serde_json::to_vec(&record)?.as_slice())?;

        let mut next = current.clone();
        next.status = Status::Done;
        next.resolution = Some(Resolution::Dismissed);
        next.linear = Some(record.issue.clone());
        next.version += 1;
        next.updated = (self.now)().max(current.updated);

        let changes = vec![
            HistoryEntry {
                at: next.updated,
                version: next.version,
                event: HistoryEvent::Linear {
                    issue: record.issue.clone(),
                },
            },
            HistoryEntry {
                at: next.updated,
                version: next.version,
                event: HistoryEvent::Answered {
                    answers: Vec::new(),
                    done: true,
                    dismissed: true,
                },
            },
        ];
        next.history.extend(changes.iter().cloned());
        let reply = Reply {
            in_reply_to: next.id.clone(),
            from: Address::user(),
            original_sender: next.sender.clone(),
            resolution: Some(Resolution::Dismissed),
            answers: Vec::new(),
            text: None,
            linear: Some(record.issue),
            reply_to: reply_command(&next.id),
        };
        let deliveries =
            reply_deliveries(&next, &reply, next.sender_awaits() || next.notify_on_linear)?;
        self.commit(txn, Some(&current), &next, changes, deliveries)?;
        Ok(Some(next))
    }

    /// The new message, routed by the forward rules, with its history entries.
    fn new_message(&self, request: PublishRequest) -> Result<(Message, Vec<HistoryEntry>)> {
        if request.title.trim().is_empty() {
            return Err(StoreError::Invalid("the title is empty".into()));
        }
        if let Some(sender) = &request.sender {
            sender.validate().map_err(StoreError::Invalid)?;
        }

        let now = (self.now)();
        let mut message = Message {
            id: format!("msg_{}", Ulid::generate()),
            version: 1,
            status: request.status.unwrap_or(Status::New),
            source: request.source.unwrap_or_else(|| "api".to_string()),
            sender: request.sender,
            subscribers: Vec::new(),
            title: request.title,
            body: request.body,
            url: request.url,
            payload: request.payload,
            labels: Vec::new(),
            questions: Vec::new(),
            answers: Vec::new(),
            review: None,
            linear: None,
            notify_on_linear: request.notify_on_linear,
            resolution: None,
            history: Vec::new(),
            created: now,
            updated: now,
        };
        let ops: Vec<Op> = request
            .subscribers
            .into_iter()
            .map(Op::AddSubscriber)
            .chain(request.labels.into_iter().map(Op::AddLabel))
            .chain(request.questions.into_iter().map(Op::AddQuestion))
            .chain(request.review.map(|review| Op::SetReview(Some(review))))
            .collect();
        message.apply(&ops).map_err(StoreError::Invalid)?;
        let forwarded = forward::route(&self.rules, &mut message, request.rules);
        let entries: Vec<HistoryEntry> = std::iter::once(HistoryEvent::Created)
            .chain(forwarded)
            .map(|event| HistoryEntry {
                at: now,
                version: 1,
                event,
            })
            .collect();
        message.history.extend(entries.iter().cloned());
        Ok((message, entries))
    }

    pub fn get(&self, id: &str) -> Result<Message> {
        let txn = self.db.begin_read()?;
        let messages = txn.open_table(MESSAGES)?;
        read_message(&messages, id)?.ok_or_else(|| StoreError::NotFound(id.to_string()))
    }

    /// The messages with these ids, without their history, read in one transaction; `None` for an unknown id.
    pub fn get_many(&self, ids: &[String]) -> Result<Vec<Option<Message>>> {
        let txn = self.db.begin_read()?;
        let messages = txn.open_table(MESSAGES)?;
        ids.iter()
            .map(|id| Ok(read_message(&messages, id)?.map(|message| message.summary())))
            .collect()
    }

    /// Applies all operations or none. An explicit forward sends even to an existing subscriber.
    pub fn patch(&self, id: &str, if_version: u64, ops: Vec<Op>) -> Result<Message> {
        self.update(id, Some(if_version), |message| {
            let mut forwards = ops.iter().filter_map(|op| match op {
                Op::Forward { to, note } => Some((to, note)),
                _ => None,
            });
            let forward = forwards.next();
            if forwards.next().is_some() {
                return Err(StoreError::Invalid("only one forward per patch".into()));
            }
            let before = forward.is_none().then(|| message.clone());
            message.apply(&ops).map_err(StoreError::Invalid)?;
            let send = if let Some((recipients, note)) = forward {
                let mut to: Vec<Address> = Vec::new();
                for address in recipients {
                    if message.has_subscriber(address)
                        && !to.iter().any(|seen| seen.same_target(address))
                    {
                        to.push(address.clone());
                    }
                }
                Send::Forward {
                    to,
                    note: note
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                }
            } else {
                if before.is_some_and(|before| before == *message) {
                    return Ok(None);
                }
                Send::Nothing
            };
            Ok(Some(Change {
                event: HistoryEvent::Updated { ops },
                send,
            }))
        })
    }

    pub fn answer(&self, id: &str, request: AnswerRequest) -> Result<Message> {
        let finish = request.resolution();
        if request.answers.is_empty() && finish.is_none() {
            return Err(StoreError::Invalid("no answers".into()));
        }
        self.update(id, request.if_version, |message| {
            let before = message.clone();
            message
                .record_answers(&request.answers)
                .map_err(StoreError::Invalid)?;
            if finish.is_some() {
                message.status = Status::Done;
                message.resolution = finish;
            }
            if *message == before {
                return Ok(None);
            }
            let send = if let Some(resolution) = finish {
                // A dismissal decides nothing: an answer given before it must not read as the user's choice.
                let answers = match resolution {
                    Resolution::Dismissed => Vec::new(),
                    _ => message.answers.clone(),
                };
                Send::Reply {
                    to_sender: message.sender_awaits(),
                    reply: Box::new(Reply {
                        in_reply_to: message.id.clone(),
                        from: Address::user(),
                        original_sender: message.sender.clone(),
                        resolution: finish,
                        answers,
                        text: None,
                        linear: None,
                        reply_to: reply_command(&message.id),
                    }),
                }
            } else {
                Send::Nothing
            };
            Ok(Some(Change {
                event: HistoryEvent::Answered {
                    answers: request.answers,
                    done: finish.is_some(),
                    dismissed: request.dismiss,
                },
                send,
            }))
        })
    }

    pub fn reply(&self, id: &str, request: ReplyRequest) -> Result<Message> {
        let from = request.from.unwrap_or_else(Address::user);
        from.validate().map_err(StoreError::Invalid)?;
        let text = request.text.filter(|text| !text.trim().is_empty());
        if text.is_none() && request.answers.is_empty() {
            return Err(StoreError::Invalid("a reply needs text or answers".into()));
        }
        self.update(id, None, |message| {
            let reply = Reply {
                in_reply_to: message.id.clone(),
                from,
                original_sender: message.sender.clone(),
                resolution: None,
                answers: request.answers,
                text,
                linear: None,
                reply_to: reply_command(&message.id),
            };
            Ok(Some(Change {
                event: HistoryEvent::Replied {
                    reply: reply.clone(),
                },
                send: Send::Reply {
                    reply: Box::new(reply),
                    to_sender: true,
                },
            }))
        })
    }

    /// Every delivery not yet done or given up, in the order they were queued.
    pub fn deliveries(&self) -> Result<Vec<Delivery>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(DELIVERIES)?;
        let mut found = Vec::new();
        for entry in table.iter()? {
            let (seq, value) = entry?;
            let mut delivery: Delivery = serde_json::from_slice(value.value())?;
            delivery.seq = seq.value();
            found.push(delivery);
        }
        Ok(found)
    }

    /// Records one attempt of delivery `seq` in the message's history, without changing the message's version, and
    /// drops the delivery once it succeeded or was given up.
    pub fn record_attempt(&self, seq: u64, outcome: Outcome) -> Result<()> {
        let txn = self.db.begin_write()?;
        let delivery = {
            let table = txn.open_table(DELIVERIES)?;
            table
                .get(seq)?
                .map(|value| serde_json::from_slice::<Delivery>(value.value()))
                .transpose()?
        };
        let Some(mut delivery) = delivery else {
            return Ok(());
        };
        delivery.attempt += 1;
        let (ok, error, retry_at) = match outcome {
            Outcome::Delivered => (true, None, None),
            Outcome::Failed { error, retry_at } => (false, Some(error), retry_at),
        };
        {
            let mut table = txn.open_table(DELIVERIES)?;
            match retry_at {
                Some(due) => {
                    delivery.due = due;
                    table.insert(seq, serde_json::to_vec(&delivery)?.as_slice())?;
                }
                None => {
                    table.remove(seq)?;
                }
            }
        }
        let message = {
            let messages = txn.open_table(MESSAGES)?;
            read_message(&messages, &delivery.message)?
        };
        let Some(mut message) = message else {
            txn.commit()?;
            return Ok(());
        };
        let before = message.clone();
        let entry = HistoryEntry {
            at: (self.now)(),
            version: message.version,
            event: HistoryEvent::Delivered {
                to: delivery.to,
                reply: delivery.reply,
                ok,
                attempt: delivery.attempt,
                error,
                retry_at,
            },
        };
        message.history.push(entry.clone());
        self.commit(txn, Some(&before), &message, vec![entry], Vec::new())
    }

    /// The most recently updated first, without their history.
    pub fn list(&self, query: &ListQuery) -> Result<Vec<Message>> {
        let subscriber = query
            .subscriber
            .as_deref()
            .map(str::parse::<Address>)
            .transpose()
            .map_err(StoreError::Invalid)?;
        let limit = query
            .limit
            .unwrap_or(ListQuery::DEFAULT_LIMIT)
            .min(MAX_LIST_LIMIT);

        let txn = self.db.begin_read()?;
        let index = txn.open_table(BY_STATUS)?;
        let mut keys: Vec<(i128, String)> = Vec::new();
        match query.status {
            Some(status) => {
                let range = (status.as_str(), i128::MIN, "")..(status.as_str(), i128::MAX, "");
                for entry in index.range(range)? {
                    let (key, _) = entry?;
                    let (_, updated, id) = key.value();
                    keys.push((updated, id.to_string()));
                }
            }
            None => {
                for entry in index.iter()? {
                    let (key, _) = entry?;
                    let (_, updated, id) = key.value();
                    keys.push((updated, id.to_string()));
                }
            }
        }
        keys.sort_unstable_by(|a, b| b.cmp(a));

        let messages = txn.open_table(MESSAGES)?;
        let mut found = Vec::new();
        for (_, id) in keys {
            if found.len() >= limit {
                break;
            }
            let Some(message) = read_message(&messages, &id)? else {
                continue;
            };
            if query
                .source
                .as_deref()
                .is_some_and(|source| message.source != source)
            {
                continue;
            }
            if subscriber
                .as_ref()
                .is_some_and(|subscriber| !message.has_subscriber(subscriber))
            {
                continue;
            }
            let mut summary = message.summary();
            if query.omit_payload {
                summary.payload = None;
            }
            found.push(summary);
        }
        Ok(found)
    }

    /// Hands each message with `status` to `each`, in no particular order, and returns the sequence number of the
    /// last event, all from one snapshot: the events after it are the changes `each` didn't see.
    pub fn scan_status(&self, status: Status, mut each: impl FnMut(Message)) -> Result<u64> {
        let txn = self.db.begin_read()?;
        let last_seq = last_event_seq(&txn.open_table(EVENTS)?, &txn.open_table(META)?)?;
        let index = txn.open_table(BY_STATUS)?;
        let messages = txn.open_table(MESSAGES)?;
        let range = (status.as_str(), i128::MIN, "")..(status.as_str(), i128::MAX, "");
        for entry in index.range(range)? {
            let (key, _) = entry?;
            if let Some(message) = read_message(&messages, key.value().2)? {
                each(message);
            }
        }
        Ok(last_seq)
    }

    pub fn events_after(&self, after: u64, limit: usize) -> Result<Vec<Event>> {
        Ok(self.events_since(after, limit)?.0)
    }

    /// The events after `after`, at most `limit`, with the sequence number of the last event from the same snapshot.
    /// A purge may have removed the events up to it, so a reader that got fewer than `limit` has seen everything up
    /// to that number and goes on from there.
    pub fn events_since(&self, after: u64, limit: usize) -> Result<(Vec<Event>, u64)> {
        #[cfg(test)]
        self.events_reads.fetch_add(1, Ordering::SeqCst);
        let txn = self.db.begin_read()?;
        let events = txn.open_table(EVENTS)?;
        let mut found = Vec::new();
        for entry in events
            .range::<u64>((Bound::Excluded(after), Bound::Unbounded))?
            .take(limit)
        {
            let (_, value) = entry?;
            found.push(serde_json::from_slice(value.value())?);
        }
        let last = last_event_seq(&events, &txn.open_table(META)?)?;
        Ok((found, last))
    }

    pub fn counts(&self) -> Result<Counts> {
        Ok(self.state.borrow().counts)
    }

    /// Removes the done messages last updated before `before`, with their events, and records the time it ran. The
    /// idempotency keys that name them stay, so a retry of a purged publish is refused rather than published again;
    /// so do their feed item ids, so a feed that replays a purged item still has it dropped, and their queued
    /// deliveries, which carry their own body. Returns how many messages it removed.
    pub fn purge(&self, before: Timestamp) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut write_state = self.write_state.lock().expect("write state lock");
        let (purged, next_state) = {
            let mut index = txn.open_table(BY_STATUS)?;
            let done = Status::Done.as_str();
            let mut keys: Vec<(i128, String)> = Vec::new();
            for entry in index.range((done, i128::MIN, "")..(done, before.as_nanosecond(), ""))? {
                let (key, _) = entry?;
                let (_, updated, id) = key.value();
                keys.push((updated, id.to_string()));
            }
            let mut messages = txn.open_table(MESSAGES)?;
            let mut linear_tickets = txn.open_table(LINEAR_TICKETS)?;
            let mut linear_by_issue = txn.open_table(LINEAR_BY_ISSUE)?;
            for (updated, id) in &keys {
                index.remove((done, *updated, id.as_str()))?;
                messages.remove(id.as_str())?;
                let removed_issue = linear_tickets
                    .remove(id.as_str())?
                    .and_then(|bytes| serde_json::from_slice::<LinearRecord>(bytes.value()).ok())
                    .map(|record| record.issue.id);
                if let Some(issue_id) = removed_issue {
                    linear_by_issue.remove(issue_id.as_str())?;
                }
            }
            let ids_set: HashSet<String> = keys.into_iter().map(|(_, id)| id).collect();
            let now_ts = (self.now)();

            let mut meta = txn.open_table(META)?;
            let mut events = txn.open_table(EVENTS)?;
            let last = last_event_seq(&events, &meta)?;
            if last > 0 {
                meta.insert(META_LAST_EVENT, last)?;
            }
            events.retain(|_, value| {
                let Ok(probe) = serde_json::from_slice::<StoredEventProbe>(value) else {
                    return true;
                };
                match probe.kind.as_deref() {
                    Some("purged") => probe.at.is_none_or(|at| at >= before),
                    _ => probe
                        .message
                        .is_none_or(|message| !ids_set.contains(&message.id)),
                }
            })?;

            let next_state = if !ids_set.is_empty() {
                let mut next_counts = write_state.counts;
                next_counts.done = next_counts.done.saturating_sub(ids_set.len() as u64);
                let mut ids: Vec<String> = ids_set.iter().cloned().collect();
                ids.sort();
                let seq = last + 1;
                let event = Event {
                    seq,
                    counts: next_counts,
                    body: EventBody::Purged { at: now_ts, ids },
                };
                events.insert(seq, serde_json::to_vec(&event)?.as_slice())?;
                meta.insert(META_LAST_EVENT, seq)?;
                Some(StoreState {
                    last_seq: seq.max(write_state.last_seq),
                    counts: next_counts,
                })
            } else {
                None
            };

            let now = now_ts.as_second().max(0) as u64;
            meta.insert(META_LAST_PURGE, now)?;
            (ids_set.len(), next_state)
        };
        txn.commit()?;
        if let Some(updated) = next_state {
            *write_state = updated;
            self.state.send_replace(updated);
        }
        Ok(purged)
    }

    /// When [`Store::purge`] last ran.
    pub fn last_purge(&self) -> Result<Option<Timestamp>> {
        let txn = self.db.begin_read()?;
        let meta = txn.open_table(META)?;
        Ok(meta
            .get(META_LAST_PURGE)?
            .and_then(|value| Timestamp::from_second(value.value() as i64).ok()))
    }

    /// Purges the done messages older than `retention.after` once `retention.interval` has passed since the last
    /// purge, or at once when none ran yet. Returns how many messages it removed, `None` when no purge was due, and
    /// when the next purge is due.
    pub fn purge_if_due(&self, retention: Retention) -> Result<(Option<usize>, Timestamp)> {
        let now = (self.now)();
        let next_after = |last: Timestamp| {
            last.checked_add(retention.interval)
                .unwrap_or(Timestamp::MAX)
        };
        if let Some(last) = self.last_purge()?
            && next_after(last) > now
        {
            return Ok((None, next_after(last)));
        }
        let before = now.checked_sub(retention.after).unwrap_or(Timestamp::MIN);
        let purged = self.purge(before)?;
        Ok((Some(purged), next_after(now)))
    }

    /// `change` edits the message and names the history event, or returns `None` when it
    /// changed nothing.
    fn update(
        &self,
        id: &str,
        if_version: Option<u64>,
        change: impl FnOnce(&mut Message) -> Result<Option<Change>>,
    ) -> Result<Message> {
        let txn = self.db.begin_write()?;
        let current = {
            let messages = txn.open_table(MESSAGES)?;
            read_message(&messages, id)?.ok_or_else(|| StoreError::NotFound(id.to_string()))?
        };
        if let Some(expected) = if_version
            && expected != current.version
        {
            return Err(StoreError::Conflict {
                expected,
                current: Box::new(current),
            });
        }
        let mut next = current.clone();
        let Some(change) = change(&mut next)? else {
            return Ok(current);
        };
        next.version += 1;
        next.updated = (self.now)().max(current.updated);
        let entry = HistoryEntry {
            at: next.updated,
            version: next.version,
            event: change.event,
        };
        next.history.push(entry.clone());
        let deliveries = match &change.send {
            Send::Nothing => Vec::new(),
            Send::Forward { to, note } => forward_deliveries(&next, to, note.as_deref())?,
            Send::Reply { reply, to_sender } => reply_deliveries(&next, reply, *to_sender)?,
        };
        self.commit(txn, Some(&current), &next, vec![entry], deliveries)?;
        Ok(next)
    }

    /// Stores the message with an event for each of `changes` and queues `deliveries`, all in `txn`.
    fn commit(
        &self,
        txn: WriteTransaction,
        old: Option<&Message>,
        message: &Message,
        changes: Vec<HistoryEntry>,
        deliveries: Vec<Delivery>,
    ) -> Result<()> {
        let mut write_state = self.write_state.lock().expect("write state lock");
        let mut next_counts = write_state.counts;
        if let Some(old) = old {
            next_counts.remove_message(old);
        }
        next_counts.add_message(message);
        let previous_status = old.map(|m| m.status).filter(|&prev| prev != message.status);

        let enqueued = !deliveries.is_empty();
        let seq = {
            txn.open_table(MESSAGES)?
                .insert(message.id.as_str(), serde_json::to_vec(message)?.as_slice())?;

            let mut index = txn.open_table(BY_STATUS)?;
            if let Some(old) = old {
                index.remove(index_key(old))?;
            }
            index.insert(index_key(message), ())?;

            if enqueued {
                let mut queue = txn.open_table(DELIVERIES)?;
                for (key, delivery) in (last_key(&queue)? + 1..).zip(deliveries) {
                    queue.insert(key, serde_json::to_vec(&delivery)?.as_slice())?;
                }
            }

            let mut events = txn.open_table(EVENTS)?;
            let mut seq = last_event_seq(&events, &txn.open_table(META)?)?;
            let summary = message.summary();
            for change in changes {
                seq += 1;
                let event = Event {
                    seq,
                    counts: next_counts,
                    body: EventBody::Message {
                        previous_status,
                        change: Box::new(change),
                        message: Box::new(summary.clone()),
                    },
                };
                events.insert(seq, serde_json::to_vec(&event)?.as_slice())?;
            }
            seq
        };
        txn.commit()?;
        let updated = StoreState {
            last_seq: seq.max(write_state.last_seq),
            counts: next_counts,
        };
        *write_state = updated;
        self.state.send_replace(updated);
        if enqueued {
            self.deliveries.send_modify(|count| *count += 1);
        }
        Ok(())
    }
}

fn init(db: &Database) -> Result<StoreState> {
    let txn = db.begin_write()?;
    let state = {
        let mut meta = txn.open_table(META)?;
        let schema = meta.get(META_SCHEMA)?.map(|value| value.value());
        match schema {
            None => {
                meta.insert(META_SCHEMA, SCHEMA_VERSION)?;
            }
            Some(SCHEMA_VERSION) => {}
            Some(other) if other < SCHEMA_VERSION => {
                return Err(StoreError::Invalid(format!(
                    "the database has schema version {other}, older than this server's {SCHEMA_VERSION}, and \
                     can't be migrated: move it aside to start an empty one"
                )));
            }
            Some(other) => {
                return Err(StoreError::Invalid(format!(
                    "the database has schema version {other}; this server knows {SCHEMA_VERSION}"
                )));
            }
        }
        let messages = txn.open_table(MESSAGES)?;
        let by_status = txn.open_table(BY_STATUS)?;
        txn.open_table(IDEMPOTENCY)?;
        txn.open_table(FEEDS)?;
        txn.open_table(FEED_ITEMS)?;
        txn.open_table(DELIVERIES)?;
        txn.open_table(LINEAR_TICKETS)?;
        txn.open_table(LINEAR_BY_ISSUE)?;
        let events = txn.open_table(EVENTS)?;
        let last_seq = last_event_seq(&events, &meta)?;
        let mut counts = Counts::default();
        for entry in by_status.iter()? {
            let (key, _) = entry?;
            let (status_str, _, id) = key.value();
            if let Ok(status) = status_str.parse::<Status>() {
                counts.add(status);
                if status == Status::Pending
                    && read_message(&messages, id)?.is_some_and(|m| m.is_waiting())
                {
                    counts.waiting += 1;
                }
            }
        }
        StoreState { last_seq, counts }
    };
    txn.commit()?;
    Ok(state)
}

fn last_key(table: &impl ReadableTable<u64, &'static [u8]>) -> Result<u64> {
    Ok(table.last()?.map(|(key, _)| key.value()).unwrap_or(0))
}

fn last_event_seq(
    events: &impl ReadableTable<u64, &'static [u8]>,
    meta: &impl ReadableTable<&'static str, u64>,
) -> Result<u64> {
    let kept = meta.get(META_LAST_EVENT)?.map_or(0, |value| value.value());
    Ok(last_key(events)?.max(kept))
}

/// Minimal fields read from a stored event row during purge pruning.
#[derive(Deserialize)]
struct StoredEventProbe {
    kind: Option<String>,
    message: Option<MessageId>,
    at: Option<Timestamp>,
}

#[derive(Deserialize)]
struct MessageId {
    id: String,
}

fn reply_command(id: &str) -> String {
    format!("hc-inbox-cli reply {id} --text …")
}

fn queued(message: &Message, to: Address, reply: bool, body: String) -> Delivery {
    Delivery {
        seq: 0,
        message: message.id.clone(),
        to,
        reply,
        body,
        attempt: 0,
        due: message.updated,
    }
}

/// The message, for each of `to` other than the user.
fn message_deliveries(message: &Message, to: &[Address]) -> Result<Vec<Delivery>> {
    let body = serde_json::to_string(&message.summary())?;
    Ok(queued_messages(message, to, &body))
}

fn forward_deliveries(
    message: &Message,
    to: &[Address],
    note: Option<&str>,
) -> Result<Vec<Delivery>> {
    #[derive(Serialize)]
    struct Forwarded {
        #[serde(flatten)]
        message: Message,
        forwarded: bool,
    }

    let mut snapshot = message.summary();
    if let Some(note) = note {
        if !snapshot.body.is_empty() {
            snapshot.body.push_str("\n\n");
        }
        snapshot.body.push_str(note);
    }
    let body = serde_json::to_string(&Forwarded {
        message: snapshot,
        forwarded: true,
    })?;
    Ok(queued_messages(message, to, &body))
}

fn queued_messages(message: &Message, to: &[Address], body: &str) -> Vec<Delivery> {
    to.iter()
        .filter(|subscriber| subscriber.kind != AddressKind::User)
        .map(|subscriber| queued(message, subscriber.clone(), false, body.to_owned()))
        .collect()
}

/// A reply goes to the message's subscribers and, with `to_sender`, to its sender, except the user and whoever wrote
/// it. So whoever asked the user hears the answer without subscribing.
fn reply_deliveries(message: &Message, reply: &Reply, to_sender: bool) -> Result<Vec<Delivery>> {
    let sender = message.sender.iter().filter(|_| to_sender);
    let mut targets: Vec<&Address> = Vec::new();
    for target in sender.chain(&message.subscribers) {
        if target.kind != AddressKind::User
            && !target.same_target(&reply.from)
            && !targets.iter().any(|seen| seen.same_target(target))
        {
            targets.push(target);
        }
    }
    let body = serde_json::to_string(reply)?;
    Ok(targets
        .into_iter()
        .map(|target| queued(message, target.clone(), true, body.clone()))
        .collect())
}

fn index_key(message: &Message) -> (&str, i128, &str) {
    (
        message.status.as_str(),
        message.updated.as_nanosecond(),
        message.id.as_str(),
    )
}

fn read_message(
    messages: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &str,
) -> Result<Option<Message>> {
    match messages.get(id)? {
        Some(value) => Ok(Some(serde_json::from_slice(value.value())?)),
        None => Ok(None),
    }
}

fn read_linear(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    id: &str,
) -> Result<Option<LinearRecord>> {
    match table.get(id)? {
        Some(value) => Ok(Some(serde_json::from_slice(value.value())?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};

    use super::*;
    use hc_inbox_proto::{AddressKind, Answer, Question, ReviewRequest};
    use jiff::SignedDuration;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("inbox.redb")).unwrap();
        (dir, store)
    }

    fn publish(store: &Store, title: &str) -> Message {
        store
            .publish(PublishRequest {
                title: title.into(),
                ..Default::default()
            })
            .unwrap()
            .0
    }

    #[cfg(unix)]
    #[test]
    fn a_fresh_database_and_its_folders_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let path = state.join("hc-inbox/inbox.redb");
        let _store = Store::open(&path).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join("hc-inbox")), 0o700);
    }

    #[test]
    fn an_older_schema_is_refused_with_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.redb");
        drop(Store::open(&path).unwrap());
        {
            let db = Database::create(&path).unwrap();
            let txn = db.begin_write().unwrap();
            txn.open_table(META)
                .unwrap()
                .insert(META_SCHEMA, 1)
                .unwrap();
            txn.commit().unwrap();
        }
        let err = format!("{:#}", Store::open(&path).err().unwrap());
        assert!(err.contains("schema version 1, older than"), "{err}");
        assert!(err.contains("move it aside"), "{err}");
    }

    #[test]
    fn payload_numbers_survive_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.redb");
        let raw = r#"{"big":18446744073709551617,"exact":0.10000000000000000000001}"#;
        let request: PublishRequest =
            serde_json::from_str(&format!(r#"{{"title":"t","payload":{raw}}}"#)).unwrap();
        let id = {
            let store = Store::open(&path).unwrap();
            store.publish(request).unwrap().0.id
        };
        let store = Store::open(&path).unwrap();
        let message = store.get(&id).unwrap();
        assert_eq!(message.payload.unwrap().get(), raw);
    }

    #[test]
    fn list_orders_by_full_update_time_within_a_millisecond() {
        static NOW: AtomicI64 = AtomicI64::new(0);
        fn clock() -> Timestamp {
            Timestamp::from_nanosecond(NOW.load(AtomicOrdering::SeqCst).into()).unwrap()
        }
        let (_dir, mut store) = store();
        store.now = clock;
        let base: i64 = 1_800_000_000_000_000_000;
        NOW.store(base, AtomicOrdering::SeqCst);
        let mut ids = [publish(&store, "a").id, publish(&store, "b").id];
        ids.sort();
        let [lower, higher] = ids;

        NOW.store(base + 200_000, AtomicOrdering::SeqCst);
        store
            .patch(&higher, 1, vec![Op::AddLabel("x".into())])
            .unwrap();
        NOW.store(base + 400_000, AtomicOrdering::SeqCst);
        store
            .patch(&lower, 1, vec![Op::AddLabel("x".into())])
            .unwrap();

        let first = store
            .list(&ListQuery {
                limit: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(first[0].id, lower);
        let pending = store
            .list(&ListQuery {
                status: Some(Status::Pending),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pending[0].id, lower);
    }

    #[test]
    fn a_second_open_fails_while_the_first_holds_the_file() {
        let (dir, _store) = store();
        assert!(Store::open(&dir.path().join("inbox.redb")).is_err());
    }

    #[test]
    fn messages_and_events_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.redb");
        let id = {
            let store = Store::open(&path).unwrap();
            let message = publish(&store, "hello");
            store
                .patch(&message.id, 1, vec![Op::SetStatus(Status::Done)])
                .unwrap();
            message.id
        };
        let store = Store::open(&path).unwrap();
        assert_eq!(store.last_seq(), 2);
        let message = store.get(&id).unwrap();
        assert_eq!(message.version, 2);
        assert_eq!(message.history.len(), 2);
        assert_eq!(publish(&store, "next").version, 1);
        assert_eq!(store.last_seq(), 3);
    }

    #[test]
    fn status_index_follows_updates() {
        let (_dir, store) = store();
        let message = publish(&store, "hello");
        store
            .patch(&message.id, 1, vec![Op::SetStatus(Status::Done)])
            .unwrap();
        let by = |status| {
            store
                .list(&ListQuery {
                    status: Some(status),
                    ..Default::default()
                })
                .unwrap()
                .len()
        };
        assert_eq!(by(Status::Pending), 0);
        assert_eq!(by(Status::Done), 1);
        assert_eq!(
            store.counts().unwrap(),
            Counts {
                done: 1,
                ..Default::default()
            }
        );
    }

    #[test]
    fn list_orders_by_update_and_filters() {
        let (_dir, store) = store();
        let first = publish(&store, "first");
        let second = store
            .publish(PublishRequest {
                title: "second".into(),
                source: Some("feed:github".into()),
                subscribers: vec![Address::new(AddressKind::Bot, "triage")],
                ..Default::default()
            })
            .unwrap()
            .0;
        std::thread::sleep(std::time::Duration::from_millis(2));
        store
            .patch(&first.id, 1, vec![Op::AddLabel("ci".into())])
            .unwrap();

        let ids = |query: ListQuery| -> Vec<String> {
            store
                .list(&query)
                .unwrap()
                .into_iter()
                .map(|message| message.id)
                .collect()
        };
        assert_eq!(
            ids(ListQuery::default()),
            [first.id.clone(), second.id.clone()]
        );
        assert_eq!(
            ids(ListQuery {
                limit: Some(1),
                ..Default::default()
            }),
            std::slice::from_ref(&first.id)
        );
        assert_eq!(
            ids(ListQuery {
                source: Some("feed:github".into()),
                ..Default::default()
            }),
            std::slice::from_ref(&second.id)
        );
        assert_eq!(
            ids(ListQuery {
                subscriber: Some("bot:triage".into()),
                ..Default::default()
            }),
            std::slice::from_ref(&second.id)
        );
        assert!(
            store.list(&ListQuery::default()).unwrap()[0]
                .history
                .is_empty()
        );
        assert!(matches!(
            store.list(&ListQuery {
                subscriber: Some("mail:x".into()),
                ..Default::default()
            }),
            Err(StoreError::Invalid(_))
        ));
    }

    #[test]
    fn feed_replays_are_dropped_and_checkpoints_survive_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inbox.redb");
        let item = |title: &str| PublishRequest {
            title: title.into(),
            source: Some("feed:hooks".into()),
            ..Default::default()
        };
        {
            let store = Store::open(&path).unwrap();
            assert_eq!(store.feed_checkpoint("hooks").unwrap(), None);
            let first = store
                .publish_feed_item("hooks", Some("a"), Some("1"), item("first"))
                .unwrap()
                .unwrap();
            assert_eq!(first.source, "feed:hooks");
            assert_eq!(
                store.feed_checkpoint("hooks").unwrap().as_deref(),
                Some("1")
            );
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store.feed_checkpoint("hooks").unwrap().as_deref(),
            Some("1")
        );
        let replay = store
            .publish_feed_item("hooks", Some("a"), Some("2"), item("again"))
            .unwrap();
        assert!(replay.is_none());
        assert_eq!(
            store.feed_checkpoint("hooks").unwrap().as_deref(),
            Some("2")
        );
        assert_eq!(store.last_seq(), 1);

        assert!(
            store
                .publish_feed_item("other", Some("a"), None, item("same id, other feed"))
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .publish_feed_item("hooks", None, None, item("no id"))
                .unwrap()
                .is_some()
        );
        assert_eq!(store.feed_checkpoint("other").unwrap(), None);
        assert_eq!(store.list(&ListQuery::default()).unwrap().len(), 3);
    }

    #[test]
    fn a_rejected_feed_item_keeps_the_checkpoint() {
        let (_dir, store) = store();
        let err = store
            .publish_feed_item("hooks", Some("a"), Some("1"), PublishRequest::default())
            .unwrap_err();
        assert!(matches!(err, StoreError::Invalid(_)));
        assert_eq!(store.feed_checkpoint("hooks").unwrap(), None);
    }

    #[test]
    fn idempotency_key_returns_the_first_message() {
        let (_dir, store) = store();
        let request = PublishRequest {
            title: "once".into(),
            idempotency_key: Some("k1".into()),
            ..Default::default()
        };
        let (first, created) = store.publish(request.clone()).unwrap();
        assert!(created);
        let (again, created) = store.publish(request).unwrap();
        assert!(!created);
        assert_eq!(again.id, first.id);
        assert_eq!(store.last_seq(), 1);
        assert_eq!(store.list(&ListQuery::default()).unwrap().len(), 1);
    }

    #[test]
    fn stale_version_conflicts_and_failed_ops_change_nothing() {
        let (_dir, store) = store();
        let message = publish(&store, "hello");
        let err = store
            .patch(&message.id, 7, vec![Op::SetStatus(Status::Done)])
            .unwrap_err();
        match err {
            StoreError::Conflict { expected, current } => {
                assert_eq!(expected, 7);
                assert_eq!(current.version, 1);
            }
            other => panic!("expected a conflict, got {other:?}"),
        }

        let err = store
            .patch(
                &message.id,
                1,
                vec![Op::SetStatus(Status::Done), Op::SetTitle(String::new())],
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Invalid(_)));
        let unchanged = store.get(&message.id).unwrap();
        assert_eq!(unchanged.status, Status::Pending);
        assert_eq!(unchanged.version, 1);
        assert_eq!(store.last_seq(), 1);
    }

    #[test]
    fn no_op_patch_records_nothing() {
        let (_dir, store) = store();
        let message = publish(&store, "hello");
        let same = store
            .patch(&message.id, 1, vec![Op::SetTitle("hello".into())])
            .unwrap();
        assert_eq!(same.version, 1);
        assert_eq!(store.last_seq(), 1);
    }

    #[test]
    fn answers_and_replies_are_recorded() {
        let (_dir, store) = store();
        let message = store
            .publish(PublishRequest {
                title: "Deploy failed".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                questions: vec![Question {
                    id: String::new(),
                    prompt: "Roll back?".into(),
                    context: None,
                    choices: vec!["Roll back".into(), "Wait".into()],
                    recommended: Some("Roll back".into()),
                    multi: false,
                }],
                ..Default::default()
            })
            .unwrap()
            .0;
        let answered = store
            .answer(
                &message.id,
                AnswerRequest {
                    if_version: Some(1),
                    answers: vec![Answer {
                        question: "q1".into(),
                        selected: vec!["Roll back".into()],
                        other: None,
                        note: None,
                    }],
                    done: true,
                    dismiss: false,
                },
            )
            .unwrap();
        assert_eq!(answered.status, Status::Done);
        assert_eq!(answered.resolution, Some(Resolution::Answered));

        let replied = store
            .reply(
                &message.id,
                ReplyRequest {
                    from: Some(Address::new(AddressKind::Bot, "triage")),
                    text: Some("Rolled back".into()),
                    answers: vec![],
                },
            )
            .unwrap();
        assert_eq!(replied.version, 3);
        let HistoryEvent::Replied { reply } = &replied.history.last().unwrap().event else {
            panic!("expected a reply");
        };
        assert_eq!(
            reply.original_sender,
            Some(Address::new(AddressKind::Hc, "t12"))
        );
        assert_eq!(reply.in_reply_to, message.id);

        let events = store.events_after(0, 10).unwrap();
        let names: Vec<_> = events.iter().map(Event::event_name).collect();
        assert_eq!(names, ["created", "answered", "replied"]);
        assert_eq!(store.events_after(2, 10).unwrap()[0].seq, 3);
        assert!(
            events
                .iter()
                .all(|event| event.message().is_none_or(|m| m.history.is_empty()))
        );
    }
    fn targets(store: &Store) -> Vec<(String, bool)> {
        store
            .deliveries()
            .unwrap()
            .into_iter()
            .map(|delivery| (delivery.to.to_string(), delivery.reply))
            .collect()
    }

    fn triage_rule() -> Vec<Rule> {
        let config: crate::forward::ForwardConfig = toml::from_str(
            "name = \"triage\"\nmatch = { source = \"feed:*\" }\nto = \"bot:triage\"",
        )
        .unwrap();
        vec![Rule::new(&config).unwrap()]
    }

    #[test]
    fn a_forwarded_feed_item_is_queued_for_the_bot_in_the_same_change() {
        let (_dir, mut store) = store();
        store.set_rules(triage_rule());
        let message = store
            .publish_feed_item(
                "hooks",
                Some("a"),
                None,
                PublishRequest {
                    title: "Deploy failed".into(),
                    source: Some("feed:hooks".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(message.status, Status::Triage);
        assert_eq!(message.version, 1);
        let names: Vec<_> = message.history.iter().map(|e| e.event.name()).collect();
        assert_eq!(names, ["created", "forwarded"]);
        assert_eq!(store.last_seq(), 2);

        let queued = store.deliveries().unwrap();
        assert_eq!(queued.len(), 1);
        let body: Message = serde_json::from_str(&queued[0].body).unwrap();
        assert_eq!(body.status, Status::Triage);
        assert_eq!(body.version, 1);
        assert!(body.history.is_empty());

        let cli = publish(&store, "from the cli");
        assert_eq!(cli.status, Status::Pending);
        assert_eq!(store.deliveries().unwrap().len(), 1);
    }

    #[test]
    fn attempts_are_recorded_without_a_new_version() {
        let (_dir, store) = store();
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                subscribers: vec![Address::new(AddressKind::Bot, "triage")],
                ..Default::default()
            })
            .unwrap()
            .0;
        let seq = store.deliveries().unwrap()[0].seq;
        let retry_at = Timestamp::now();
        store
            .record_attempt(
                seq,
                Outcome::Failed {
                    error: "busy".into(),
                    retry_at: Some(retry_at),
                },
            )
            .unwrap();
        let queued = store.deliveries().unwrap();
        assert_eq!((queued[0].attempt, queued[0].due), (1, retry_at));
        store.record_attempt(seq, Outcome::Delivered).unwrap();
        assert!(store.deliveries().unwrap().is_empty());

        let after = store.get(&message.id).unwrap();
        assert_eq!(after.version, 1);
        assert_eq!(after.updated, message.updated);
        let delivered: Vec<_> = after.history[1..]
            .iter()
            .map(|entry| match &entry.event {
                HistoryEvent::Delivered { ok, attempt, .. } => (entry.version, *ok, *attempt),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(delivered, [(1, false, 1), (1, true, 2)]);
        store
            .patch(&message.id, 1, vec![Op::AddLabel("still v1".into())])
            .unwrap();
    }

    #[test]
    fn a_given_up_delivery_leaves_the_queue() {
        let (_dir, store) = store();
        store
            .publish(PublishRequest {
                title: "t".into(),
                subscribers: vec![Address::new(AddressKind::Http, "x")],
                ..Default::default()
            })
            .unwrap();
        let seq = store.deliveries().unwrap()[0].seq;
        store
            .record_attempt(
                seq,
                Outcome::Failed {
                    error: "bad url".into(),
                    retry_at: None,
                },
            )
            .unwrap();
        assert!(store.deliveries().unwrap().is_empty());
        store.record_attempt(seq, Outcome::Delivered).unwrap();
    }

    #[test]
    fn replies_reach_the_subscribers_and_the_sender_but_never_their_author() {
        let (_dir, store) = store();
        let bot = Address::new(AddressKind::Bot, "triage");
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                subscribers: vec![bot.clone(), Address::user()],
                questions: vec![Question {
                    id: String::new(),
                    prompt: "Ok?".into(),
                    context: None,
                    choices: vec![],
                    recommended: None,
                    multi: false,
                }],
                ..Default::default()
            })
            .unwrap()
            .0;
        assert_eq!(targets(&store), [("bot:triage".into(), false)]);
        store.record_attempt(1, Outcome::Delivered).unwrap();

        store
            .answer(
                &message.id,
                AnswerRequest {
                    if_version: None,
                    answers: vec![Answer {
                        question: "q1".into(),
                        selected: vec![],
                        other: Some("yes".into()),
                        note: None,
                    }],
                    done: false,
                    dismiss: false,
                },
            )
            .unwrap();
        assert!(targets(&store).is_empty(), "only a finished answer replies");
        store
            .answer(
                &message.id,
                AnswerRequest {
                    done: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let queued = store.deliveries().unwrap();
        assert_eq!(
            targets(&store),
            [("hc:t12".into(), true), ("bot:triage".into(), true)],
            "the user's answer reaches the sender too"
        );
        let reply: Reply = serde_json::from_str(&queued[0].body).unwrap();
        assert_eq!(reply.from, Address::user());
        assert_eq!(reply.original_sender, message.sender);
        assert_eq!(reply.resolution, Some(Resolution::Answered));
        assert_eq!(reply.answers[0].other.as_deref(), Some("yes"));
        assert_eq!(
            reply.reply_to,
            format!("hc-inbox-cli reply {} --text …", message.id)
        );
        for delivery in queued {
            store
                .record_attempt(delivery.seq, Outcome::Delivered)
                .unwrap();
        }

        store
            .reply(
                &message.id,
                ReplyRequest {
                    from: Some(bot),
                    text: Some("Done".into()),
                    answers: vec![],
                },
            )
            .unwrap();
        assert_eq!(targets(&store), [("hc:t12".into(), true)]);
    }

    fn question() -> Question {
        Question {
            id: String::new(),
            prompt: "Ok?".into(),
            context: None,
            choices: vec!["Yes".into(), "No".into()],
            recommended: None,
            multi: false,
        }
    }

    /// A message from the agent in `t12` for the user alone, as `publish --to user --status pending` sends it.
    fn from_agent(store: &Store, request: PublishRequest) -> Message {
        store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                subscribers: vec![Address::user()],
                status: Some(Status::Pending),
                ..request
            })
            .unwrap()
            .0
    }

    fn finish(store: &Store, id: &str, dismiss: bool) -> Message {
        store
            .answer(
                id,
                AnswerRequest {
                    done: !dismiss,
                    dismiss,
                    ..Default::default()
                },
            )
            .unwrap()
    }

    /// The replies queued, as (to, resolution), dropped from the queue as delivered.
    fn replies(store: &Store) -> Vec<(String, Option<Resolution>)> {
        store
            .deliveries()
            .unwrap()
            .into_iter()
            .map(|delivery| {
                assert!(delivery.reply);
                let reply: Reply = serde_json::from_str(&delivery.body).unwrap();
                store
                    .record_attempt(delivery.seq, Outcome::Delivered)
                    .unwrap();
                (delivery.to.to_string(), reply.resolution)
            })
            .collect()
    }

    #[test]
    fn the_users_answer_reaches_a_sender_who_asked_the_user_alone() {
        let (_dir, store) = store();
        let message = from_agent(
            &store,
            PublishRequest {
                questions: vec![question(), question()],
                ..Default::default()
            },
        );
        assert!(targets(&store).is_empty(), "the user is told in the inbox");
        let answer = |question: &str, done| {
            store
                .answer(
                    &message.id,
                    AnswerRequest {
                        if_version: None,
                        answers: vec![Answer {
                            question: question.into(),
                            selected: vec!["Yes".into()],
                            other: None,
                            note: None,
                        }],
                        done,
                        dismiss: false,
                    },
                )
                .unwrap()
        };
        answer("q1", false);
        assert!(targets(&store).is_empty(), "the message is still open");
        let answered = answer("q2", true);
        assert_eq!(answered.resolution, Some(Resolution::Answered));

        let queued = store.deliveries().unwrap();
        assert_eq!(targets(&store), [("hc:t12".into(), true)]);
        let reply: Reply = serde_json::from_str(&queued[0].body).unwrap();
        assert_eq!(reply.from, Address::user());
        assert_eq!(reply.resolution, Some(Resolution::Answered));
        let answers: Vec<_> = reply.answers.iter().map(|a| a.question.as_str()).collect();
        assert_eq!(answers, ["q1", "q2"], "every answer, not only the last");
    }

    #[test]
    fn finishing_a_terminal_review_with_saved_answers_notifies_the_sender() {
        let (_dir, store) = store();
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                subscribers: vec![Address::new(AddressKind::Bot, "triage"), Address::user()],
                status: Some(Status::Pending),
                questions: vec![question(), question()],
                review: Some(ReviewRequest::Diff {
                    repo: None,
                    base: Some("main".into()),
                    commit: None,
                    pr: None,
                    staged: false,
                    unstaged: false,
                    uncommitted: false,
                    terminal: Some("t12".into()),
                }),
                ..Default::default()
            })
            .unwrap()
            .0;
        for delivery in store.deliveries().unwrap() {
            assert!(!delivery.reply);
            store
                .record_attempt(delivery.seq, Outcome::Delivered)
                .unwrap();
        }
        let answer = |question: &str| Answer {
            question: question.into(),
            selected: vec!["Yes".into()],
            other: None,
            note: None,
        };
        let after_q2 = store
            .answer(
                &message.id,
                AnswerRequest {
                    if_version: Some(message.version),
                    answers: vec![answer("q2")],
                    done: false,
                    dismiss: false,
                },
            )
            .unwrap();
        let after_q1 = store
            .answer(
                &after_q2.id,
                AnswerRequest {
                    if_version: Some(after_q2.version),
                    answers: vec![answer("q1")],
                    done: false,
                    dismiss: false,
                },
            )
            .unwrap();
        assert_eq!(after_q1.answers, [answer("q2"), answer("q1")]);
        assert!(targets(&store).is_empty(), "partial answers wait");

        let done = store
            .answer(
                &after_q1.id,
                AnswerRequest {
                    if_version: Some(after_q1.version),
                    answers: after_q1.answers.clone(),
                    done: true,
                    dismiss: false,
                },
            )
            .unwrap();
        assert_eq!(
            done.answers,
            [answer("q2"), answer("q1")],
            "resending the saved answers duplicates or reorders none"
        );
        let expected = [
            ("hc:t12".to_string(), Some(Resolution::Answered)),
            ("bot:triage".to_string(), Some(Resolution::Answered)),
        ];
        assert_eq!(replies(&store), expected);

        let err = store
            .answer(
                &done.id,
                AnswerRequest {
                    if_version: Some(after_q1.version),
                    answers: done.answers.clone(),
                    done: true,
                    dismiss: false,
                },
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::Conflict { .. }));
    }

    #[test]
    fn finishing_with_a_blank_question_sends_the_answers_given() {
        let (_dir, store) = store();
        let message = from_agent(
            &store,
            PublishRequest {
                questions: vec![question(), question()],
                ..Default::default()
            },
        );
        store
            .answer(
                &message.id,
                AnswerRequest {
                    if_version: None,
                    answers: vec![Answer {
                        question: "q1".into(),
                        selected: vec!["Yes".into()],
                        other: None,
                        note: None,
                    }],
                    done: false,
                    dismiss: false,
                },
            )
            .unwrap();
        let done = finish(&store, &message.id, false);
        assert_eq!(done.status, Status::Done);
        assert_eq!(done.resolution, Some(Resolution::Answered));
        let queued = store.deliveries().unwrap();
        assert_eq!(targets(&store), [("hc:t12".into(), true)]);
        let reply: Reply = serde_json::from_str(&queued[0].body).unwrap();
        assert_eq!(reply.resolution, Some(Resolution::Answered));
        assert_eq!(reply.answers.len(), 1);
        assert_eq!(reply.answers[0].question, "q1");
    }

    #[test]
    fn a_dismissed_question_tells_its_sender_and_the_subscribers() {
        let (_dir, store) = store();
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                subscribers: vec![Address::new(AddressKind::Bot, "triage"), Address::user()],
                status: Some(Status::Pending),
                questions: vec![question()],
                ..Default::default()
            })
            .unwrap()
            .0;
        store.record_attempt(1, Outcome::Delivered).unwrap();

        let dismissed = finish(&store, &message.id, true);
        assert_eq!(dismissed.status, Status::Done);
        assert_eq!(dismissed.resolution, Some(Resolution::Dismissed));
        assert_eq!(
            dismissed.history.last().unwrap().event,
            HistoryEvent::Answered {
                answers: vec![],
                done: true,
                dismissed: true
            }
        );
        let dismissed = Some(Resolution::Dismissed);
        assert_eq!(
            replies(&store),
            [
                ("hc:t12".into(), dismissed),
                ("bot:triage".into(), dismissed)
            ]
        );

        finish(&store, &message.id, true);
        assert!(replies(&store).is_empty(), "nothing changed, nothing sent");
    }

    #[test]
    fn a_sender_hears_how_a_message_finished_only_when_it_asked_for_something() {
        let (_dir, store) = store();
        let file = ReviewRequest::File {
            path: "/plan.md".into(),
            terminal: None,
        };
        let diff = ReviewRequest::Diff {
            repo: None,
            base: Some("main".into()),
            commit: None,
            pr: None,
            staged: false,
            unstaged: false,
            uncommitted: false,
            terminal: Some("t12".into()),
        };
        let to_sender = |resolution| vec![("hc:t12".to_string(), Some(resolution))];
        let cases = [
            ("a notice", None, false, vec![]),
            ("a dismissed notice", None, true, vec![]),
            (
                "a file review approved without notes",
                Some(file.clone()),
                false,
                to_sender(Resolution::Answered),
            ),
            (
                "a dismissed file review",
                Some(file),
                true,
                to_sender(Resolution::Dismissed),
            ),
            (
                "a diff review approved without notes",
                Some(diff.clone()),
                false,
                to_sender(Resolution::Answered),
            ),
            (
                "a dismissed diff review",
                Some(diff),
                true,
                to_sender(Resolution::Dismissed),
            ),
        ];
        for (what, review, dismiss, expected) in cases {
            let message = from_agent(
                &store,
                PublishRequest {
                    review,
                    ..Default::default()
                },
            );
            finish(&store, &message.id, dismiss);
            assert_eq!(replies(&store), expected, "{what}");
        }
    }

    #[test]
    fn a_dismissal_after_a_partial_answer_carries_no_answers() {
        let (_dir, store) = store();
        let bot = Address::new(AddressKind::Bot, "triage");
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                subscribers: vec![bot, Address::user()],
                status: Some(Status::Pending),
                questions: vec![question(), question()],
                ..Default::default()
            })
            .unwrap()
            .0;
        store.record_attempt(1, Outcome::Delivered).unwrap();
        let chosen = Answer {
            question: "q1".into(),
            selected: vec!["Yes".into()],
            other: None,
            note: None,
        };
        store
            .answer(
                &message.id,
                AnswerRequest {
                    answers: vec![chosen.clone()],
                    ..Default::default()
                },
            )
            .unwrap();

        let dismissed = finish(&store, &message.id, true);
        assert_eq!(
            dismissed.answers,
            [chosen],
            "the message keeps what was answered"
        );
        let queued = store.deliveries().unwrap();
        assert_eq!(
            targets(&store),
            [("hc:t12".into(), true), ("bot:triage".into(), true)]
        );
        for delivery in queued {
            let reply: Reply = serde_json::from_str(&delivery.body).unwrap();
            assert_eq!(reply.resolution, Some(Resolution::Dismissed));
            assert!(
                reply.answers.is_empty(),
                "an earlier answer isn't the user's choice once they dismiss"
            );
        }
    }

    /// A message with a question and a diff review, also sent to a bot.
    fn question_and_diff_review(store: &Store) -> Message {
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::new(AddressKind::Hc, "t12")),
                subscribers: vec![Address::new(AddressKind::Bot, "triage"), Address::user()],
                status: Some(Status::Pending),
                questions: vec![question()],
                review: Some(ReviewRequest::Diff {
                    repo: Some("/work/app".into()),
                    base: Some("main".into()),
                    commit: None,
                    pr: None,
                    staged: false,
                    unstaged: false,
                    uncommitted: false,
                    terminal: None,
                }),
                ..Default::default()
            })
            .unwrap()
            .0;
        for delivery in store.deliveries().unwrap() {
            assert!(!delivery.reply);
            store
                .record_attempt(delivery.seq, Outcome::Delivered)
                .unwrap();
        }
        message
    }

    fn no() -> Answer {
        Answer {
            question: "q1".into(),
            selected: vec!["No".into()],
            other: None,
            note: None,
        }
    }

    #[test]
    fn approving_or_dismissing_a_diff_review_tells_the_sender_and_subscribers() {
        let (_dir, store) = store();
        let both = |resolution| {
            [
                ("hc:t12".to_string(), Some(resolution)),
                ("bot:triage".to_string(), Some(resolution)),
            ]
        };
        let patched = question_and_diff_review(&store);
        let closed = store
            .patch(
                &patched.id,
                patched.version,
                vec![
                    Op::SetStatus(Status::Done),
                    Op::SetResolution(Resolution::Answered),
                ],
            )
            .unwrap();
        assert_eq!(closed.resolution, Some(Resolution::Answered));
        assert!(replies(&store).is_empty(), "a PATCH sends no reply");

        let bare = question_and_diff_review(&store);
        finish(&store, &bare.id, false);
        assert_eq!(replies(&store), both(Resolution::Answered));

        let answered = question_and_diff_review(&store);
        store
            .answer(
                &answered.id,
                AnswerRequest {
                    answers: vec![no()],
                    done: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(replies(&store), both(Resolution::Answered));

        let dismissed = question_and_diff_review(&store);
        finish(&store, &dismissed.id, true);
        assert_eq!(replies(&store), both(Resolution::Dismissed));
    }

    #[test]
    fn the_users_text_reaches_the_sender_of_any_message() {
        let (_dir, store) = store();
        let message = from_agent(&store, PublishRequest::default());
        store
            .reply(
                &message.id,
                ReplyRequest {
                    from: None,
                    text: Some("Change the second step".into()),
                    answers: vec![],
                },
            )
            .unwrap();
        assert_eq!(replies(&store), [("hc:t12".into(), None)]);
    }

    #[test]
    fn a_sender_who_subscribed_hears_once_and_the_user_is_never_sent_a_reply() {
        let (_dir, store) = store();
        let agent = Address::new(AddressKind::Hc, "t12");
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(agent.clone()),
                subscribers: vec![Address::user(), agent],
                status: Some(Status::Pending),
                questions: vec![question()],
                ..Default::default()
            })
            .unwrap()
            .0;
        store.record_attempt(1, Outcome::Delivered).unwrap();
        finish(&store, &message.id, false);
        assert_eq!(
            replies(&store),
            [("hc:t12".into(), Some(Resolution::Answered))]
        );

        let chat = store
            .publish(PublishRequest {
                title: "t".into(),
                sender: Some(Address::user()),
                subscribers: vec![Address::user()],
                status: Some(Status::Pending),
                questions: vec![question()],
                ..Default::default()
            })
            .unwrap()
            .0;
        finish(&store, &chat.id, false);
        assert!(replies(&store).is_empty());
    }

    #[test]
    fn forwarding_delivers_only_to_its_recipients_that_remain_subscribed() {
        let (_dir, store) = store();
        let message = store
            .publish(PublishRequest {
                title: "t".into(),
                subscribers: vec![Address::user()],
                ..Default::default()
            })
            .unwrap()
            .0;
        let message = store
            .patch(
                &message.id,
                1,
                vec![Op::AddSubscriber(Address::new(AddressKind::Bot, "triage"))],
            )
            .unwrap();
        assert!(
            targets(&store).is_empty(),
            "a bot adding itself hears nothing"
        );

        let forwarded = store
            .patch(
                &message.id,
                message.version,
                vec![Op::Forward {
                    to: vec![
                        Address::new(AddressKind::Hc, "t5"),
                        Address::new(AddressKind::Bot, "triage"),
                        Address::new(AddressKind::Bot, "triage"),
                    ],
                    note: None,
                }],
            )
            .unwrap();
        let queued = store.deliveries().unwrap();
        assert_eq!(
            targets(&store),
            [("hc:t5".into(), false), ("bot:triage".into(), false)],
            "a forward reaches a subscriber the message already had"
        );
        let body: Message = serde_json::from_str(&queued[0].body).unwrap();
        assert_eq!(body.version, forwarded.version);
        assert_eq!(body.status, Status::Pending);
        assert_eq!(body.resolution, None);
        for delivery in queued {
            store
                .record_attempt(delivery.seq, Outcome::Delivered)
                .unwrap();
        }

        let gone = Address::new(AddressKind::Hc, "t9");
        store
            .patch(
                &message.id,
                forwarded.version,
                vec![
                    Op::Forward {
                        to: vec![gone.clone(), Address::new(AddressKind::Hc, "t5")],
                        note: None,
                    },
                    Op::RemoveSubscriber(gone),
                    Op::AddSubscriber(Address::new(AddressKind::Hc, "t6")),
                ],
            )
            .unwrap();
        assert_eq!(
            targets(&store),
            [("hc:t5".into(), false)],
            "only explicitly forwarded and retained subscribers are sent the message"
        );
    }

    #[test]
    fn forwarding_preserves_every_status_and_resolution_even_for_an_existing_subscriber() {
        for status in Status::ALL {
            let (_dir, store) = store();
            let (message, _) = store
                .publish(PublishRequest {
                    title: "t".into(),
                    subscribers: vec![Address::user()],
                    ..Default::default()
                })
                .unwrap();
            let target = Address::new(AddressKind::Bot, "triage");
            let resolution = (status == Status::Done).then_some(Resolution::Dismissed);
            let message = store
                .patch(
                    &message.id,
                    message.version,
                    [Op::SetStatus(status), Op::AddSubscriber(target.clone())]
                        .into_iter()
                        .chain(resolution.map(Op::SetResolution))
                        .collect(),
                )
                .unwrap();
            let ops = vec![Op::Forward {
                to: vec![target],
                note: Some("   ".into()),
            }];
            let forwarded = store
                .patch(&message.id, message.version, ops.clone())
                .unwrap();
            assert_eq!(forwarded.status, status);
            assert_eq!(forwarded.resolution, resolution);
            assert_eq!(forwarded.version, message.version + 1);
            assert!(matches!(
                store.patch(&message.id, message.version, ops),
                Err(StoreError::Conflict { .. })
            ));
            let queued = store.deliveries().unwrap();
            assert_eq!(queued.len(), 1);
            let sent: Message = serde_json::from_str(&queued[0].body).unwrap();
            assert_eq!(sent.status, status);
            assert_eq!(sent.resolution, resolution);
            assert!(sent.body.is_empty(), "a blank note is not appended");
        }
    }

    const DAY: i64 = 24 * 60 * 60;

    fn days(n: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + n * DAY).unwrap()
    }

    #[test]
    fn a_purge_removes_done_messages_updated_before_it_with_their_events() {
        static NOW: AtomicI64 = AtomicI64::new(0);
        fn clock() -> Timestamp {
            Timestamp::from_second(NOW.load(AtomicOrdering::SeqCst)).unwrap()
        }
        let (_dir, mut store) = store();
        store.now = clock;
        NOW.store(days(0).as_second(), AtomicOrdering::SeqCst);
        let (old, _) = store
            .publish(PublishRequest {
                title: "old".into(),
                idempotency_key: Some("k".into()),
                ..Default::default()
            })
            .unwrap();
        finish(&store, &old.id, true);
        let open = publish(&store, "still pending");
        let recent = publish(&store, "recent");
        NOW.store(days(40).as_second(), AtomicOrdering::SeqCst);
        finish(&store, &recent.id, false);

        assert_eq!(store.purge(days(30)).unwrap(), 1);
        assert!(matches!(store.get(&old.id), Err(StoreError::NotFound(_))));
        assert_eq!(store.get(&open.id).unwrap().status, Status::Pending);
        assert_eq!(store.get(&recent.id).unwrap().status, Status::Done);
        let events = store.events_after(0, 100).unwrap();
        assert!(
            events
                .iter()
                .all(|event| event.message().is_none_or(|m| m.id != old.id))
        );
        assert!(
            events
                .iter()
                .any(|event| event.message().is_some_and(|m| m.id == open.id))
        );
        assert!(events.iter().any(|event| matches!(
            &event.body,
            EventBody::Purged { ids, .. } if ids == &vec![old.id.clone()]
        )));
        let counts = store.counts().unwrap();
        assert_eq!((counts.pending, counts.waiting, counts.done), (1, 1, 1));
        assert_eq!(store.last_purge().unwrap(), Some(days(40)));

        let retry = store.publish(PublishRequest {
            title: "old".into(),
            idempotency_key: Some("k".into()),
            ..Default::default()
        });
        assert!(
            matches!(retry, Err(StoreError::Purged { ref id, .. }) if *id == old.id),
            "a retry of a purged publish publishes nothing: {retry:?}"
        );
        assert_eq!(store.counts().unwrap().done, 1);
    }

    #[test]
    fn a_purged_feed_item_is_still_dropped_when_replayed() {
        let (_dir, store) = store();
        let item = |title: &str| {
            store.publish_feed_item(
                "hooks",
                Some("a"),
                None,
                PublishRequest {
                    title: title.into(),
                    source: Some("feed:hooks".into()),
                    ..Default::default()
                },
            )
        };
        let message = item("first").unwrap().unwrap();
        finish(&store, &message.id, true);
        assert_eq!(store.purge(Timestamp::MAX).unwrap(), 1);
        assert_eq!(item("replayed").unwrap(), None);
    }

    #[test]
    fn a_purge_never_lets_a_sequence_number_be_reused() {
        static NOW: AtomicI64 = AtomicI64::new(0);
        fn clock() -> Timestamp {
            Timestamp::from_second(NOW.load(AtomicOrdering::SeqCst)).unwrap()
        }
        let (dir, mut store) = store();
        store.now = clock;
        NOW.store(days(0).as_second(), AtomicOrdering::SeqCst);
        let message = publish(&store, "last change");
        finish(&store, &message.id, true);
        let last = store.last_seq();
        NOW.store(days(10).as_second(), AtomicOrdering::SeqCst);
        assert_eq!(store.purge(days(5)).unwrap(), 1);
        let purge_seq = last + 1;
        assert_eq!(store.last_seq(), purge_seq);
        let (events, newest) = store.events_since(0, 100).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, purge_seq);
        assert!(matches!(
            &events[0].body,
            EventBody::Purged { ids, .. } if ids == &vec![message.id.clone()]
        ));
        assert_eq!(newest, purge_seq);

        // Once the purge tombstone itself ages out, its sequence number stays reserved in meta.
        NOW.store(days(50).as_second(), AtomicOrdering::SeqCst);
        assert_eq!(store.purge(days(30)).unwrap(), 0);
        let (events, newest) = store.events_since(0, 100).unwrap();
        assert!(events.is_empty());
        assert_eq!(newest, purge_seq, "a reader goes on from the purged events");
        drop(store);

        let store = Store::open(&dir.path().join("inbox.redb")).unwrap();
        assert_eq!(store.last_seq(), purge_seq);
        let mut seen = Vec::new();
        assert_eq!(
            store
                .scan_status(Status::Done, |m| seen.push(m.id))
                .unwrap(),
            purge_seq
        );
        publish(&store, "next");
        let events = store.events_after(0, 100).unwrap();
        assert_eq!(events[0].seq, purge_seq + 1);
        assert_eq!(store.last_seq(), purge_seq + 1);
    }

    #[test]
    fn a_delivery_queued_for_a_purged_message_is_recorded_without_it() {
        let (_dir, store) = store();
        let (message, _) = store
            .publish(PublishRequest {
                title: "t".into(),
                subscribers: vec![Address::new(AddressKind::Hc, "t6")],
                ..Default::default()
            })
            .unwrap();
        finish(&store, &message.id, true);
        let queued = store.deliveries().unwrap();
        assert!(!queued.is_empty());
        assert_eq!(store.purge(Timestamp::MAX).unwrap(), 1);
        for delivery in queued {
            store
                .record_attempt(delivery.seq, Outcome::Delivered)
                .unwrap();
        }
        assert!(store.deliveries().unwrap().is_empty());
    }

    #[test]
    fn purges_come_once_per_interval_and_their_time_survives_a_reopen() {
        static NOW: AtomicI64 = AtomicI64::new(0);
        fn clock() -> Timestamp {
            Timestamp::from_second(NOW.load(AtomicOrdering::SeqCst)).unwrap()
        }
        let set = |day| NOW.store(days(day).as_second(), AtomicOrdering::SeqCst);
        let retention = Retention {
            after: SignedDuration::from_hours(30 * 24),
            interval: SignedDuration::from_hours(7 * 24),
        };
        let (dir, mut store) = store();
        store.now = clock;
        set(0);
        let message = publish(&store, "done");
        finish(&store, &message.id, true);
        assert_eq!(
            store.purge_if_due(retention).unwrap(),
            (Some(0), days(7)),
            "none ran yet"
        );
        set(6);
        assert_eq!(store.purge_if_due(retention).unwrap(), (None, days(7)));
        drop(store);

        let mut store = Store::open(&dir.path().join("inbox.redb")).unwrap();
        store.now = clock;
        assert_eq!(store.purge_if_due(retention).unwrap(), (None, days(7)));
        set(7);
        assert_eq!(
            store.purge_if_due(retention).unwrap(),
            (Some(0), days(14)),
            "kept for 30 days"
        );
        set(31);
        assert_eq!(store.purge_if_due(retention).unwrap(), (Some(1), days(38)));
        assert!(store.get(&message.id).is_err());
    }

    #[test]
    fn notify_on_linear_delivers_tracking_notice_to_sender_and_subscribers() {
        let (_dir, store) = store();
        let sender = Address::new(AddressKind::Hc, "t12");
        let bot = Address::new(AddressKind::Bot, "triage");

        let (quiet, _) = store
            .publish(PublishRequest {
                title: "quiet".into(),
                sender: Some(sender.clone()),
                subscribers: vec![Address::user(), bot.clone()],
                status: Some(Status::Pending),
                ..Default::default()
            })
            .unwrap();
        for d in store.deliveries().unwrap() {
            store.record_attempt(d.seq, Outcome::Delivered).unwrap();
        }
        let record = |id: &str, linked: bool| LinearRecord {
            issue: LinearIssue {
                id: id.into(),
                identifier: "SOL-1".into(),
                url: "https://linear.app/x/issue/SOL-1".into(),
                linked,
            },
            team_id: "team-1".into(),
            questions: BTreeMap::new(),
            documents: Vec::new(),
        };
        store
            .save_linear(&quiet.id, None, record("iss-1", true))
            .unwrap();
        assert!(store.deliveries().unwrap().is_empty());

        let (loud, _) = store
            .publish(PublishRequest {
                title: "loud".into(),
                sender: Some(sender.clone()),
                subscribers: vec![Address::user(), bot.clone()],
                status: Some(Status::Pending),
                notify_on_linear: true,
                ..Default::default()
            })
            .unwrap();
        for d in store.deliveries().unwrap() {
            store.record_attempt(d.seq, Outcome::Delivered).unwrap();
        }
        store
            .save_linear(&loud.id, None, record("iss-2", true))
            .unwrap();
        let deliveries = store.deliveries().unwrap();
        assert_eq!(
            deliveries.len(),
            2,
            "sender and non-user subscribers receive tracking notice"
        );
        assert_eq!(deliveries[0].to, sender);
        assert_eq!(deliveries[1].to, bot);
        for d in &deliveries {
            assert!(d.reply);
            let reply: Reply = serde_json::from_str(&d.body).unwrap();
            assert_eq!(reply.resolution, None);
            assert!(reply.linear.as_ref().unwrap().linked);
            store.record_attempt(d.seq, Outcome::Delivered).unwrap();
        }

        // Unlinking sends no tracking notice; re-tracking sends it again.
        store
            .save_linear(&loud.id, None, record("iss-2", false))
            .unwrap();
        assert!(store.deliveries().unwrap().is_empty());
        store
            .save_linear(&loud.id, None, record("iss-2", true))
            .unwrap();
        let retrack = store.deliveries().unwrap();
        assert_eq!(retrack.len(), 2);
        for d in retrack {
            store.record_attempt(d.seq, Outcome::Delivered).unwrap();
        }

        // A webhook/feed message has no sender; subscribers still receive the tracking notice.
        let (feed_msg, _) = store
            .publish(PublishRequest {
                title: "from feed".into(),
                sender: None,
                subscribers: vec![Address::user(), bot.clone()],
                status: Some(Status::Pending),
                notify_on_linear: true,
                ..Default::default()
            })
            .unwrap();
        for d in store.deliveries().unwrap() {
            store.record_attempt(d.seq, Outcome::Delivered).unwrap();
        }
        store
            .save_linear(&feed_msg.id, None, record("iss-3", true))
            .unwrap();
        let deliveries = store.deliveries().unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].to, bot);
        assert!(deliveries[0].reply);
        let reply: Reply = serde_json::from_str(&deliveries[0].body).unwrap();
        assert_eq!(reply.original_sender, None);
        assert_eq!(reply.resolution, None);
        assert!(reply.linear.as_ref().unwrap().linked);
    }

    #[test]
    fn delivery_wakeup_fires_only_when_deliveries_are_queued() {
        let (_dir, store) = store();
        let mut enqueued = store.subscribe_deliveries();

        let notice = publish(&store, "user only");
        assert!(!enqueued.has_changed().unwrap());

        store
            .patch(&notice.id, 1, vec![Op::SetTitle("edited".into())])
            .unwrap();
        assert!(!enqueued.has_changed().unwrap());

        store
            .answer(
                &notice.id,
                AnswerRequest {
                    dismiss: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!enqueued.has_changed().unwrap());

        assert_eq!(store.purge(Timestamp::MAX).unwrap(), 1);
        assert!(!enqueued.has_changed().unwrap());

        let (sent, _) = store
            .publish(PublishRequest {
                title: "to terminal".into(),
                subscribers: vec![Address::new(AddressKind::Hc, "t1")],
                ..Default::default()
            })
            .unwrap();
        assert!(enqueued.has_changed().unwrap());
        enqueued.borrow_and_update();

        let seq = store.deliveries().unwrap()[0].seq;
        store
            .record_attempt(
                seq,
                Outcome::Failed {
                    error: "busy".into(),
                    retry_at: Some(Timestamp::now()),
                },
            )
            .unwrap();
        assert!(!enqueued.has_changed().unwrap());

        store.record_attempt(seq, Outcome::Delivered).unwrap();
        assert!(!enqueued.has_changed().unwrap());

        store
            .patch(
                &sent.id,
                sent.version,
                vec![Op::Forward {
                    to: vec![Address::new(AddressKind::Hc, "t2")],
                    note: None,
                }],
            )
            .unwrap();
        assert!(enqueued.has_changed().unwrap());
    }
}
