use crate::model::{
    Address, Answer, HistoryEntry, Message, Payload, Question, Resolution, ReviewRequest, Status,
};
use crate::ops::Op;
use serde::{Deserialize, Serialize};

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

/// The query of `GET /v1/events`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventsQuery {
    /// Sends the events after this sequence number, then follows new ones; `0` replays all of
    /// them. Without it (or a `Last-Event-ID` header) only new events are sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
}

/// One change, as the event stream sends it. The SSE `id` is `seq` and the SSE `event` is
/// the name of `change.event`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub change: HistoryEntry,
    /// The message after the change, without its history.
    pub message: Message,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub new: u64,
    pub triage: u64,
    pub pending: u64,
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
}
