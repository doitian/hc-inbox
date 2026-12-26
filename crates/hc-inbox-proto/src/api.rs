use std::fmt;
use std::str::FromStr;

use crate::model::{
    Address, Answer, HistoryEntry, HistoryEvent, Message, Payload, Question, Resolution,
    ReviewRequest, Status,
};
use crate::ops::Op;
use jiff::Timestamp;
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// `POST /v1/messages`. An unknown key is refused rather than dropped: a misspelled or obsolete `subscribers` would
/// otherwise publish to the forward rules' targets instead.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishRequest {
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Defaults to `api`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<Address>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscribers: Vec<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Payload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewRequest>,
    /// Defaults to `new`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// A retry with the same key returns the message the first request created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Checks the forward rules even though `subscribers` is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rules: bool,
    /// Sends a notice reply to `sender` and `subscribers` when the user tracks the message in Linear.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_on_linear: bool,
}

/// The query of `GET /v1/messages`. Results are the most recently updated first. An unknown parameter is refused, so
/// a misspelled filter doesn't list everything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// An address in its string form, such as `bot:triage` or `user`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Defaults to [`ListQuery::DEFAULT_LIMIT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Leaves `payload` out of the listed messages.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_payload: bool,
}

impl ListQuery {
    pub const DEFAULT_LIMIT: usize = 100;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListResponse {
    pub messages: Vec<Message>,
}

/// `PATCH /v1/messages/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchRequest {
    pub if_version: u64,
    pub ops: Vec<Op>,
}

/// `POST /v1/messages/{id}/answers`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    #[serde(default)]
    pub answers: Vec<Answer>,
    /// Finishes the message as `done`, resolution `answered`.
    #[serde(default)]
    pub done: bool,
    /// Finishes the message as `done`, resolution `dismissed`: the user won't answer it. Takes precedence over
    /// `done`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dismiss: bool,
}

impl AnswerRequest {
    /// How the request finishes the message, if it does.
    pub fn resolution(&self) -> Option<Resolution> {
        if self.dismiss {
            Some(Resolution::Dismissed)
        } else {
            self.done.then_some(Resolution::Answered)
        }
    }
}

/// `POST /v1/messages/{id}/replies`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyRequest {
    /// Defaults to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Address>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answer>,
}

/// `POST /v1/messages/{id}/linear` and the query of `DELETE /v1/messages/{id}/linear`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinearRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_version: Option<u64>,
    /// Project name, `slugId` or id for `POST /linear`; `""` clears any project on re-track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

/// Names an event kind for `GET /v1/events?events=…` and `hc-inbox-cli watch --event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventName {
    Created,
    Updated,
    Forwarded,
    Answered,
    Replied,
    Linear,
    Delivered,
    Purged,
}

impl EventName {
    pub const ALL: [EventName; 8] = [
        EventName::Created,
        EventName::Updated,
        EventName::Forwarded,
        EventName::Answered,
        EventName::Replied,
        EventName::Linear,
        EventName::Delivered,
        EventName::Purged,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EventName::Created => "created",
            EventName::Updated => "updated",
            EventName::Forwarded => "forwarded",
            EventName::Answered => "answered",
            EventName::Replied => "replied",
            EventName::Linear => "linear",
            EventName::Delivered => "delivered",
            EventName::Purged => "purged",
        }
    }

    pub fn from_history(event: &HistoryEvent) -> Self {
        match event {
            HistoryEvent::Created => EventName::Created,
            HistoryEvent::Updated { .. } => EventName::Updated,
            HistoryEvent::Forwarded { .. } => EventName::Forwarded,
            HistoryEvent::Answered { .. } => EventName::Answered,
            HistoryEvent::Replied { .. } => EventName::Replied,
            HistoryEvent::Linear { .. } => EventName::Linear,
            HistoryEvent::Delivered { .. } => EventName::Delivered,
        }
    }

    pub fn parse_list(list: &str) -> Result<Vec<EventName>, String> {
        let mut names = Vec::new();
        for part in list.split(',') {
            let name: EventName = part.trim().parse()?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Err("expected at least one event name".into());
        }
        Ok(names)
    }
}

impl fmt::Display for EventName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EventName {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        EventName::ALL
            .into_iter()
            .find(|name| name.as_str() == s)
            .ok_or_else(|| {
                format!(
                    "unknown event {s:?}, expected created, updated, forwarded, answered, replied, \
                     linear, delivered or purged"
                )
            })
    }
}

/// The query of `GET /v1/events`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventsQuery {
    /// Sends the events after this sequence number, then follows new ones; `0` replays all of
    /// them. Without it (or a `Last-Event-ID` header) only new events are sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Only message changes whose message has this status after the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// An address in its string form, such as `bot:triage` or `user`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Comma-separated [`EventName`]s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<String>,
    /// Leaves `payload` out of event messages.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_payload: bool,
}

impl EventsQuery {
    pub fn into_filter(&self) -> Result<EventsFilter, String> {
        let subscriber = self
            .subscriber
            .as_deref()
            .map(str::parse::<Address>)
            .transpose()?;
        let events = self
            .events
            .as_deref()
            .map(EventName::parse_list)
            .transpose()?;
        Ok(EventsFilter {
            status: self.status,
            subscriber,
            source: self.source.clone(),
            message: self.message.clone(),
            events,
            omit_payload: self.omit_payload,
        })
    }
}

/// Validated event stream filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventsFilter {
    pub status: Option<Status>,
    pub subscriber: Option<Address>,
    pub source: Option<String>,
    pub message: Option<String>,
    pub events: Option<Vec<EventName>>,
    pub omit_payload: bool,
}

impl EventsFilter {
    pub fn matches(&self, event: &Event) -> bool {
        if let Some(names) = &self.events
            && !names.contains(&event.event_name_enum())
        {
            return false;
        }
        match &event.body {
            EventBody::Message { message, .. } => {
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
            EventBody::Purged { ids, .. } => {
                self.status.is_none()
                    && self.subscriber.is_none()
                    && self.source.is_none()
                    && self.message.as_ref().is_none_or(|id| ids.contains(id))
            }
        }
    }
}

/// One change or purge, as the event stream sends it. The SSE `id` is `seq` and the SSE `event`
/// is [`Event::event_name`].
///
/// Serialized and deserialized as a flat JSON object without `#[serde(flatten)]` so `Message`'s
/// raw [`Payload`] keeps every digit untouched, and stored events written before `kind` and
/// `counts` existed still load.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub seq: u64,
    pub counts: Counts,
    pub body: EventBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventBody {
    Message {
        previous_status: Option<Status>,
        change: Box<HistoryEntry>,
        /// The message after the change, without its history.
        message: Box<Message>,
    },
    Purged {
        at: Timestamp,
        ids: Vec<String>,
    },
}

impl Event {
    pub fn event_name_enum(&self) -> EventName {
        match &self.body {
            EventBody::Message { change, .. } => EventName::from_history(&change.event),
            EventBody::Purged { .. } => EventName::Purged,
        }
    }

    pub fn event_name(&self) -> &'static str {
        self.event_name_enum().as_str()
    }

    pub fn message(&self) -> Option<&Message> {
        match &self.body {
            EventBody::Message { message, .. } => Some(message),
            EventBody::Purged { .. } => None,
        }
    }

    pub fn change(&self) -> Option<&HistoryEntry> {
        match &self.body {
            EventBody::Message { change, .. } => Some(change),
            EventBody::Purged { .. } => None,
        }
    }

    pub fn without_payload(mut self) -> Self {
        if let EventBody::Message { message, .. } = &mut self.body {
            message.payload = None;
        }
        self
    }
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.body {
            EventBody::Message {
                previous_status,
                change,
                message,
            } => {
                let len = 5 + usize::from(previous_status.is_some());
                let mut state = serializer.serialize_struct("Event", len)?;
                state.serialize_field("seq", &self.seq)?;
                state.serialize_field("counts", &self.counts)?;
                state.serialize_field("kind", "message")?;
                if let Some(previous) = previous_status {
                    state.serialize_field("previous_status", previous)?;
                }
                state.serialize_field("change", change)?;
                state.serialize_field("message", message)?;
                state.end()
            }
            EventBody::Purged { at, ids } => {
                let mut state = serializer.serialize_struct("Event", 5)?;
                state.serialize_field("seq", &self.seq)?;
                state.serialize_field("counts", &self.counts)?;
                state.serialize_field("kind", "purged")?;
                state.serialize_field("at", at)?;
                state.serialize_field("ids", ids)?;
                state.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireEvent {
            seq: u64,
            #[serde(default)]
            counts: Counts,
            kind: Option<String>,
            #[serde(default)]
            previous_status: Option<Status>,
            change: Option<Box<HistoryEntry>>,
            message: Option<Box<Message>>,
            at: Option<Timestamp>,
            #[serde(default)]
            ids: Vec<String>,
        }

        let wire = WireEvent::deserialize(deserializer)?;
        let body = match wire.kind.as_deref() {
            None | Some("message") => EventBody::Message {
                previous_status: wire.previous_status,
                change: wire
                    .change
                    .ok_or_else(|| serde::de::Error::missing_field("change"))?,
                message: wire
                    .message
                    .ok_or_else(|| serde::de::Error::missing_field("message"))?,
            },
            Some("purged") => EventBody::Purged {
                at: wire
                    .at
                    .ok_or_else(|| serde::de::Error::missing_field("at"))?,
                ids: wire.ids,
            },
            Some(other) => {
                return Err(serde::de::Error::unknown_variant(
                    other,
                    &["message", "purged"],
                ));
            }
        };
        Ok(Event {
            seq: wire.seq,
            counts: wire.counts,
            body,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub new: u64,
    pub triage: u64,
    pub pending: u64,
    /// Pending messages not actively tracked in Linear (`status == Pending && !linear.linked`).
    #[serde(default)]
    pub waiting: u64,
    pub done: u64,
}

impl Counts {
    pub fn add(&mut self, status: Status) {
        match status {
            Status::New => self.new += 1,
            Status::Triage => self.triage += 1,
            Status::Pending => self.pending += 1,
            Status::Done => self.done += 1,
        }
    }

    pub fn add_message(&mut self, message: &Message) {
        self.add(message.status);
        if message.is_waiting() {
            self.waiting += 1;
        }
    }

    pub fn remove_message(&mut self, message: &Message) {
        let slot = match message.status {
            Status::New => &mut self.new,
            Status::Triage => &mut self.triage,
            Status::Pending => &mut self.pending,
            Status::Done => &mut self.done,
        };
        *slot = slot.saturating_sub(1);
        if message.is_waiting() {
            self.waiting = self.waiting.saturating_sub(1);
        }
    }

    pub fn get(&self, status: Status) -> u64 {
        match status {
            Status::New => self.new,
            Status::Triage => self.triage,
            Status::Pending => self.pending,
            Status::Done => self.done,
        }
    }

    pub fn total(&self) -> u64 {
        self.new + self.triage + self.pending + self.done
    }
}

/// Optional long-poll query parameters on `GET /v1/health`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthQuery {
    /// Waits until `last_seq > after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    /// Selects which status count `if_count` compares against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Status>,
    /// Selects `counts.waiting` for `if_count`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting: bool,
    /// Waits until the selected count differs from this value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_count: Option<u64>,
    /// Maximum wait in seconds (default [`HealthQuery::DEFAULT_TIMEOUT`], max [`HealthQuery::MAX_TIMEOUT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
}

impl HealthQuery {
    pub const DEFAULT_TIMEOUT: u64 = 300;
    pub const MAX_TIMEOUT: u64 = 600;

    pub fn validate(&self) -> Result<(), String> {
        if self.waiting && self.status.is_some() {
            return Err("set status or waiting, not both".into());
        }
        if self.after.is_some() && self.if_count.is_some() {
            return Err("set after or if_count, not both".into());
        }
        if self.if_count.is_some() && !self.waiting && self.status.is_none() {
            return Err("if_count needs status or waiting".into());
        }
        if (self.status.is_some() || self.waiting) && self.if_count.is_none() {
            return Err("status and waiting require if_count".into());
        }
        if self.timeout.is_some() && self.after.is_none() && self.if_count.is_none() {
            return Err("timeout requires after or if_count".into());
        }
        if let Some(secs) = self.timeout
            && secs > Self::MAX_TIMEOUT
        {
            return Err(format!("timeout exceeds {}s", Self::MAX_TIMEOUT));
        }
        Ok(())
    }

    pub fn is_long_poll(&self) -> bool {
        self.after.is_some() || self.if_count.is_some()
    }

    /// Whether the server should keep waiting given the current `last_seq` and `counts`.
    pub fn should_wait(&self, last_seq: u64, counts: &Counts) -> bool {
        if let Some(after) = self.after {
            return last_seq <= after;
        }
        if let Some(expected) = self.if_count {
            let current = if self.waiting {
                counts.waiting
            } else if let Some(status) = self.status {
                counts.get(status)
            } else {
                return false;
            };
            return current == expected;
        }
        false
    }
}

/// `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub version: String,
    pub last_seq: u64,
    pub counts: Counts,
    /// Whether Linear integration is configured on the server.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linear: bool,
    /// Configured Linear projects offered when tracking a message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linear_projects: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
    /// On 409, the message as it is now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Box<Message>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn design_patch_body_deserializes() {
        let patch: PatchRequest = serde_json::from_value(json!({
            "if_version": 3,
            "ops": [{ "set_status": "pending" }]
        }))
        .unwrap();
        assert_eq!(patch.if_version, 3);
        assert!(serde_json::from_value::<PatchRequest>(json!({ "ops": [] })).is_err());
    }

    #[test]
    fn list_query_encodes_as_url_query() {
        let query = ListQuery {
            status: Some(Status::Pending),
            subscriber: Some("bot:triage".into()),
            ..Default::default()
        };
        let value = serde_json::to_value(&query).unwrap();
        assert_eq!(
            value,
            json!({ "status": "pending", "subscriber": "bot:triage" })
        );
    }

    #[test]
    fn event_preserves_raw_payload_and_reads_legacy_rows() {
        let mut msg: Message = serde_json::from_value(json!({
            "id": "msg_1",
            "version": 1,
            "status": "pending",
            "source": "api",
            "title": "hello",
            "created": "2026-01-02T03:04:05Z",
            "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        msg.payload = Some(Payload::from_json(r#"{"big":18446744073709551617}"#).unwrap());
        let event = Event {
            seq: 7,
            counts: Counts {
                pending: 1,
                waiting: 1,
                ..Default::default()
            },
            body: EventBody::Message {
                previous_status: Some(Status::Triage),
                change: Box::new(HistoryEntry {
                    at: msg.updated,
                    version: 1,
                    event: HistoryEvent::Created,
                }),
                message: Box::new(msg),
            },
        };
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(encoded.contains("18446744073709551617"), "{encoded}");
        assert!(encoded.contains(r#""kind":"message""#), "{encoded}");
        let decoded: Event = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event);

        let legacy = json!({
            "seq": 3,
            "change": { "at": "2026-01-02T03:04:05Z", "version": 1, "event": "created" },
            "message": {
                "id": "msg_old", "version": 1, "status": "pending", "source": "cli",
                "title": "old", "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
            }
        });
        let legacy_event: Event = serde_json::from_value(legacy).unwrap();
        assert_eq!(legacy_event.seq, 3);
        assert_eq!(legacy_event.counts, Counts::default());
        assert_eq!(legacy_event.message().unwrap().id, "msg_old");

        let purged = Event {
            seq: 8,
            counts: Counts::default(),
            body: EventBody::Purged {
                at: "2026-01-02T03:04:05Z".parse().unwrap(),
                ids: vec!["msg_1".into()],
            },
        };
        let encoded_purged = serde_json::to_string(&purged).unwrap();
        assert!(
            encoded_purged.contains(r#""kind":"purged""#),
            "{encoded_purged}"
        );
        let decoded_purged: Event = serde_json::from_str(&encoded_purged).unwrap();
        assert_eq!(decoded_purged, purged);
    }

    #[test]
    fn health_query_validates_combinations() {
        assert!(HealthQuery::default().validate().is_ok());
        assert!(
            HealthQuery {
                waiting: true,
                if_count: Some(0),
                timeout: Some(300),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            HealthQuery {
                after: Some(5),
                timeout: Some(60),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        for invalid in [
            HealthQuery {
                waiting: true,
                status: Some(Status::Pending),
                if_count: Some(0),
                ..Default::default()
            },
            HealthQuery {
                after: Some(1),
                waiting: true,
                if_count: Some(0),
                ..Default::default()
            },
            HealthQuery {
                if_count: Some(0),
                ..Default::default()
            },
            HealthQuery {
                waiting: true,
                ..Default::default()
            },
            HealthQuery {
                timeout: Some(10),
                ..Default::default()
            },
            HealthQuery {
                after: Some(1),
                timeout: Some(601),
                ..Default::default()
            },
        ] {
            assert!(invalid.validate().is_err(), "{invalid:?}");
        }
    }
}
