use std::fmt;
use std::str::FromStr;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_json::value::RawValue;

use crate::ops::Op;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    New,
    Triage,
    Pending,
    Done,
}

impl Status {
    pub const ALL: [Status; 4] = [Status::New, Status::Triage, Status::Pending, Status::Done];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::New => "new",
            Status::Triage => "triage",
            Status::Pending => "pending",
            Status::Done => "done",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Status {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Status::ALL
            .into_iter()
            .find(|status| status.as_str() == s)
            .ok_or_else(|| format!("unknown status {s:?}, expected new, triage, pending or done"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Answered,
    Dismissed,
    Forwarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddressKind {
    /// A terminal in hc, such as `t12` or `machine/t12`.
    Hc,
    /// An hc-bot, by name.
    Bot,
    /// A URL that receives a signed POST.
    Http,
    /// The person, who sees the message pending in the TUI.
    User,
}

impl AddressKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AddressKind::Hc => "hc",
            AddressKind::Bot => "bot",
            AddressKind::Http => "http",
            AddressKind::User => "user",
        }
    }
}

impl FromStr for AddressKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "hc" => Ok(AddressKind::Hc),
            "bot" => Ok(AddressKind::Bot),
            "http" => Ok(AddressKind::Http),
            "user" => Ok(AddressKind::User),
            _ => Err(format!(
                "unknown address kind {s:?}, expected hc, bot, http or user"
            )),
        }
    }
}

/// Raw JSON kept as its exact text, so the payload stays untouched: numbers too large for
/// `u64` or `f64` keep every digit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Payload(Box<RawValue>);

impl Payload {
    pub fn from_json(text: impl Into<String>) -> Result<Self, serde_json::Error> {
        RawValue::from_string(text.into()).map(Self)
    }

    /// Only as exact as `value`, which may already have rounded large numbers.
    pub fn from_value(value: &Value) -> Self {
        Self(serde_json::value::to_raw_value(value).expect("a JSON value always serializes"))
    }

    pub fn get(&self) -> &str {
        self.0.get()
    }

    pub fn to_value(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_str(self.get())
    }
}

impl PartialEq for Payload {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

/// A sender or subscriber. Its string form is `kind:address`, or `user`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub kind: AddressKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl Address {
    pub fn new(kind: AddressKind, address: impl Into<String>) -> Self {
        Self {
            kind,
            address: Some(address.into()),
            name: None,
        }
    }

    pub fn user() -> Self {
        Self {
            kind: AddressKind::User,
            address: None,
            name: None,
        }
    }

    /// Whether both name the same destination; the display `name` doesn't count.
    pub fn same_target(&self, other: &Address) -> bool {
        self.kind == other.kind && self.address == other.address
    }

    pub fn validate(&self) -> Result<(), String> {
        match (self.kind, self.address.as_deref()) {
            (AddressKind::User, None) => Ok(()),
            (AddressKind::User, Some(_)) => Err("a user address takes no address".into()),
            (kind, None | Some("")) => Err(format!("a {} address needs an address", kind.as_str())),
            (_, Some(_)) => Ok(()),
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.address {
            Some(address) => write!(f, "{}:{address}", self.kind.as_str()),
            None => f.write_str(self.kind.as_str()),
        }
    }
}

impl FromStr for Address {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let address = match s.split_once(':') {
            Some((kind, address)) => Address::new(kind.parse()?, address),
            None => Address {
                kind: s.parse()?,
                address: None,
                name: None,
            },
        };
        address.validate()?;
        Ok(address)
    }
}

/// A question for the person, in the shape of Plannotator Inbox's `:::question` blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    /// Assigned by the server (`q1`, `q2`, …) when left empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Empty for a free-text question.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<String>,
    #[serde(default)]
    pub multi: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub question: String,
    #[serde(default)]
    pub selected: Vec<String>,
    /// Free text instead of, or besides, the choices.
    #[serde(default)]
    pub other: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

/// What the TUI opens in plannotator-tui.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewRequest {
    File {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
    /// Takes `repo` (or a legacy `terminal`) and exactly one of `base`, `commit`, `pr`,
    /// `staged`, `unstaged` and `uncommitted`.
    Diff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repo: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pr: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        staged: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unstaged: bool,
        /// Every change not yet committed: what plannotator-tui reviews when given no scope.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        uncommitted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
}

impl ReviewRequest {
    /// Legacy terminal recorded on older review requests.
    pub fn terminal(&self) -> Option<&str> {
        match self {
            ReviewRequest::File { terminal, .. } | ReviewRequest::Diff { terminal, .. } => {
                terminal.as_deref()
            }
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            ReviewRequest::File { path, .. } if path.is_empty() => {
                Err("a file review needs a path".into())
            }
            ReviewRequest::Diff {
                repo,
                base,
                commit,
                pr,
                staged,
                unstaged,
                uncommitted,
                terminal,
            } => {
                let has_repo = repo.as_deref().is_some_and(|s| !s.is_empty());
                let has_terminal = terminal.as_deref().is_some_and(|s| !s.is_empty());
                if !has_repo && !has_terminal {
                    return Err("a diff review needs a repo".into());
                }
                let scopes = [
                    base.is_some(),
                    commit.is_some(),
                    pr.is_some(),
                    *staged,
                    *unstaged,
                    *uncommitted,
                ];
                if scopes.into_iter().filter(|set| *set).count() != 1 {
                    return Err(
                        "a diff review takes exactly one of base, commit, pr, staged, unstaged and uncommitted"
                            .into(),
                    );
                }
                Ok(())
            }
            ReviewRequest::File { .. } => Ok(()),
        }
    }
}

/// The Linear issue tracking this inbox message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinearIssue {
    pub id: String,
    pub identifier: String,
    pub url: String,
    /// Whether the server is watching this issue for completion or cancellation.
    pub linked: bool,
}

/// A reply in a message's thread, built for the message's sender and its subscribers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub in_reply_to: String,
    pub from: Address,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_sender: Option<Address>,
    /// How the reply finished the message: `answered` or `dismissed`. Absent from a reply that leaves it open. A
    /// dismissal carries no `answers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Resolution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Set when this reply reports Linear tracking or completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear: Option<LinearIssue>,
    /// The command that answers this reply.
    pub reply_to: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: Timestamp,
    /// The message's version after this change.
    pub version: u64,
    #[serde(flatten)]
    pub event: HistoryEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum HistoryEvent {
    Created,
    Updated {
        ops: Vec<Op>,
    },
    Forwarded {
        to: Address,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule: Option<String>,
    },
    Answered {
        answers: Vec<Answer>,
        done: bool,
        /// Whether it finished the message as `dismissed` rather than `answered`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dismissed: bool,
    },
    Replied {
        reply: Reply,
    },
    Linear {
        issue: LinearIssue,
    },
    /// One delivery attempt. It records what happened without changing the message, so it keeps the message's
    /// version.
    Delivered {
        to: Address,
        /// Whether a reply was delivered, rather than the message.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reply: bool,
        ok: bool,
        #[serde(default = "first_attempt")]
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// When a failed delivery is tried again; absent once it is given up.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_at: Option<Timestamp>,
    },
}

fn first_attempt() -> u32 {
    1
}

impl HistoryEvent {
    pub fn name(&self) -> &'static str {
        match self {
            HistoryEvent::Created => "created",
            HistoryEvent::Updated { .. } => "updated",
            HistoryEvent::Forwarded { .. } => "forwarded",
            HistoryEvent::Answered { .. } => "answered",
            HistoryEvent::Replied { .. } => "replied",
            HistoryEvent::Linear { .. } => "linear",
            HistoryEvent::Delivered { .. } => "delivered",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// `msg_` followed by a ULID.
    pub id: String,
    /// Bumped on every change; `PATCH` checks it. A `delivered` entry records what happened without changing the
    /// message, so it keeps the version.
    pub version: u64,
    pub status: Status,
    /// Where it came in: `feed:<name>`, `cli`, `bot:<name>` or `api`.
    pub source: String,
    #[serde(default)]
    pub sender: Option<Address>,
    #[serde(default)]
    pub subscribers: Vec<Address>,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// A link to what the message is about, such as the feed item's web page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The raw feed event, untouched.
    #[serde(default)]
    pub payload: Option<Payload>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub questions: Vec<Question>,
    #[serde(default)]
    pub answers: Vec<Answer>,
    #[serde(default)]
    pub review: Option<ReviewRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linear: Option<LinearIssue>,
    /// Sends a notice reply to `sender` and `subscribers` when the user tracks this message in Linear.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_on_linear: bool,
    /// Set only when the status is `done`.
    #[serde(default)]
    pub resolution: Option<Resolution>,
    /// Left out of lists and events; `GET /v1/messages/{id}` has it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<HistoryEntry>,
    pub created: Timestamp,
    pub updated: Timestamp,
}

impl Message {
    pub fn question(&self, id: &str) -> Option<&Question> {
        self.questions.iter().find(|question| question.id == id)
    }

    pub fn has_subscriber(&self, address: &Address) -> bool {
        self.subscribers
            .iter()
            .any(|subscriber| subscriber.same_target(address))
    }

    /// Whether the sender is told that the user finished the message even by a reply that carries nothing else. It
    /// is when it asked the user for something: a question or a review.
    pub fn sender_awaits(&self) -> bool {
        !self.questions.is_empty() || self.review.is_some()
    }

    /// Whether this message waits for the person in the inbox (`pending` and not actively tracked in Linear).
    pub fn is_waiting(&self) -> bool {
        self.status == Status::Pending && !self.linear.as_ref().is_some_and(|l| l.linked)
    }

    /// The message without its history, as lists and events carry it.
    pub fn summary(&self) -> Message {
        Message {
            id: self.id.clone(),
            version: self.version,
            status: self.status,
            source: self.source.clone(),
            sender: self.sender.clone(),
            subscribers: self.subscribers.clone(),
            title: self.title.clone(),
            body: self.body.clone(),
            url: self.url.clone(),
            payload: self.payload.clone(),
            labels: self.labels.clone(),
            questions: self.questions.clone(),
            answers: self.answers.clone(),
            review: self.review.clone(),
            linear: self.linear.clone(),
            notify_on_linear: self.notify_on_linear,
            resolution: self.resolution,
            history: Vec::new(),
            created: self.created,
            updated: self.updated,
        }
    }

    pub fn summary_without_payload(&self) -> Message {
        Message {
            id: self.id.clone(),
            version: self.version,
            status: self.status,
            source: self.source.clone(),
            sender: self.sender.clone(),
            subscribers: self.subscribers.clone(),
            title: self.title.clone(),
            body: self.body.clone(),
            url: self.url.clone(),
            payload: None,
            labels: self.labels.clone(),
            questions: self.questions.clone(),
            answers: self.answers.clone(),
            review: self.review.clone(),
            linear: self.linear.clone(),
            notify_on_linear: self.notify_on_linear,
            resolution: self.resolution,
            history: Vec::new(),
            created: self.created,
            updated: self.updated,
        }
    }

    pub fn into_summary(mut self) -> Message {
        self.history.clear();
        self
    }

    pub fn without_payload(mut self) -> Self {
        self.payload = None;
        self
    }

    /// Records answers, replacing earlier answers to the same questions.
    pub fn record_answers(&mut self, answers: &[Answer]) -> Result<(), String> {
        for answer in answers {
            let question = self
                .question(&answer.question)
                .ok_or_else(|| format!("no question {:?}", answer.question))?;
            if answer.selected.is_empty() && answer.other.is_none() {
                return Err(format!(
                    "the answer to {:?} selects nothing and has no other text",
                    answer.question
                ));
            }
            if !question.multi && answer.selected.len() > 1 {
                return Err(format!("question {:?} takes one choice", answer.question));
            }
            if let Some(unknown) = answer
                .selected
                .iter()
                .find(|choice| !question.choices.contains(choice))
            {
                return Err(format!(
                    "{unknown:?} is not a choice of question {:?}",
                    answer.question
                ));
            }
        }
        for answer in answers {
            self.answers.retain(|old| old.question != answer.question);
            self.answers.push(answer.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_round_trips_through_its_string_form() {
        for text in [
            "user",
            "bot:triage",
            "hc:t12",
            "hc:machine/t12",
            "http:https://x.test/hook",
        ] {
            let address: Address = text.parse().unwrap();
            assert_eq!(address.to_string(), text);
        }
        assert_eq!(
            "http:https://x.test/hook"
                .parse::<Address>()
                .unwrap()
                .address
                .as_deref(),
            Some("https://x.test/hook")
        );
        assert!("bot".parse::<Address>().is_err());
        assert!("bot:".parse::<Address>().is_err());
        assert!("user:me".parse::<Address>().is_err());
        assert!("mail:x".parse::<Address>().is_err());
    }

    #[test]
    fn same_target_ignores_name() {
        let mut named = Address::new(AddressKind::Hc, "t12");
        named.name = Some("fix-login".into());
        assert!(named.same_target(&Address::new(AddressKind::Hc, "t12")));
        assert!(!named.same_target(&Address::new(AddressKind::Bot, "t12")));
    }

    #[test]
    fn diff_reviews_need_a_repo_or_legacy_terminal() {
        for value in [
            serde_json::json!({ "kind": "diff", "base": "main" }),
            serde_json::json!({ "kind": "diff", "repo": "", "base": "main" }),
            serde_json::json!({ "kind": "diff", "repo": "", "terminal": "", "base": "main" }),
        ] {
            let review: ReviewRequest = serde_json::from_value(value).unwrap();
            assert!(review.validate().unwrap_err().contains("needs a repo"));
        }
        for valid in [
            serde_json::json!({ "kind": "diff", "repo": "/r", "base": "main" }),
            serde_json::json!({ "kind": "diff", "terminal": "t12", "base": "main" }),
        ] {
            let review: ReviewRequest = serde_json::from_value(valid).unwrap();
            review.validate().unwrap();
        }
        assert!(
            serde_json::from_value::<ReviewRequest>(serde_json::json!({ "kind": "last" })).is_err()
        );
        let file: ReviewRequest =
            serde_json::from_value(serde_json::json!({ "kind": "file", "path": "/plan.md" }))
                .unwrap();
        file.validate().unwrap();
    }

    #[test]
    fn diff_review_needs_exactly_one_scope() {
        let review: ReviewRequest = serde_json::from_value(serde_json::json!({
            "kind": "diff", "repo": "/path/to/repo", "base": "main", "terminal": "t12"
        }))
        .unwrap();
        review.validate().unwrap();
        let both: ReviewRequest = serde_json::from_value(serde_json::json!({
            "kind": "diff", "repo": "/r", "base": "main", "staged": true, "terminal": "t12"
        }))
        .unwrap();
        assert!(both.validate().is_err());
        let none: ReviewRequest = serde_json::from_value(serde_json::json!({
            "kind": "diff", "repo": "/r", "terminal": "t12"
        }))
        .unwrap();
        assert!(none.validate().is_err());
        let uncommitted: ReviewRequest = serde_json::from_value(serde_json::json!({
            "kind": "diff", "uncommitted": true, "terminal": "t12"
        }))
        .unwrap();
        uncommitted.validate().unwrap();
        assert_eq!(
            serde_json::to_value(&review).unwrap(),
            serde_json::json!({
                "kind": "diff", "repo": "/path/to/repo", "base": "main", "terminal": "t12"
            }),
            "a request without uncommitted is stored as before"
        );
    }

    #[test]
    fn design_message_sample_deserializes() {
        let message: Message = serde_json::from_value(serde_json::json!({
            "id": "msg_01J0000000000000000000000",
            "version": 7,
            "status": "pending",
            "source": "feed:github",
            "sender": { "kind": "hc", "address": "t12", "name": "fix-login" },
            "subscribers": [{ "kind": "bot", "address": "triage" }, { "kind": "user" }],
            "title": "Deploy failed on main",
            "body": "markdown",
            "payload": { "any": "thing" },
            "labels": ["ci"],
            "questions": [{
                "id": "q1",
                "prompt": "Roll back?",
                "context": "markdown",
                "choices": ["Roll back", "Wait"],
                "recommended": "Roll back",
                "multi": false
            }],
            "answers": [{ "question": "q1", "selected": ["Roll back"], "other": null, "note": "after 5pm" }],
            "review": { "kind": "diff", "repo": "/path/to/repo", "base": "main", "terminal": "t12" },
            "resolution": null,
            "history": [
                { "at": "2026-01-02T03:04:05Z", "version": 1, "event": "created" },
                { "at": "2026-01-02T03:04:06Z", "version": 2, "event": "updated",
                  "ops": [{ "set_status": "pending" }] }
            ],
            "created": "2026-01-02T03:04:05Z",
            "updated": "2026-01-02T03:04:06Z"
        }))
        .unwrap();
        assert_eq!(message.status, Status::Pending);
        assert!(message.has_subscriber(&Address::user()));
        assert_eq!(
            message.history[1].event,
            HistoryEvent::Updated {
                ops: vec![Op::SetStatus(Status::Pending)]
            }
        );
        let back: Message =
            serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn entries_and_replies_stored_before_dismissals_still_read() {
        let stored = serde_json::json!({
            "at": "2026-01-02T03:04:05Z", "version": 2, "event": "answered", "answers": [], "done": true
        });
        let entry: HistoryEntry = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(
            entry.event,
            HistoryEvent::Answered {
                answers: vec![],
                done: true,
                dismissed: false
            }
        );
        assert_eq!(serde_json::to_value(&entry).unwrap(), stored);

        let stored = serde_json::json!({
            "in_reply_to": "msg_x", "from": { "kind": "user" }, "reply_to": "hc-inbox-cli reply msg_x --text …"
        });
        let reply: Reply = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(reply.resolution, None);
        assert_eq!(serde_json::to_value(&reply).unwrap(), stored);
    }

    #[test]
    fn record_answers_checks_choices_and_replaces() {
        let mut message: Message = serde_json::from_value(serde_json::json!({
            "id": "msg_x", "version": 1, "status": "pending", "source": "api", "title": "t",
            "questions": [{ "id": "q1", "prompt": "Roll back?", "choices": ["Roll back", "Wait"] }],
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        let answer = |selected: &[&str]| Answer {
            question: "q1".into(),
            selected: selected.iter().map(|s| s.to_string()).collect(),
            other: None,
            note: None,
        };
        assert!(message.record_answers(&[answer(&["Maybe"])]).is_err());
        assert!(
            message
                .record_answers(&[answer(&["Roll back", "Wait"])])
                .is_err()
        );
        assert!(message.record_answers(&[answer(&[])]).is_err());
        message.record_answers(&[answer(&["Wait"])]).unwrap();
        message.record_answers(&[answer(&["Roll back"])]).unwrap();
        assert_eq!(message.answers, vec![answer(&["Roll back"])]);
    }

    #[test]
    fn summary_helpers_clear_history_and_payload_as_requested() {
        let mut message: Message = serde_json::from_value(serde_json::json!({
            "id": "msg_x",
            "version": 2,
            "status": "pending",
            "source": "api",
            "title": "hello",
            "history": [{ "at": "2026-01-02T03:04:05Z", "version": 1, "event": "created" }],
            "created": "2026-01-02T03:04:05Z",
            "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap();
        message.payload = Some(Payload::from_json(r#"{"big":18446744073709551617}"#).unwrap());

        let summary = message.summary();
        assert!(summary.history.is_empty());
        assert_eq!(
            summary.payload.as_ref().unwrap().get(),
            r#"{"big":18446744073709551617}"#
        );

        let no_payload = message.summary_without_payload();
        assert!(no_payload.history.is_empty());
        assert!(no_payload.payload.is_none());
        assert_eq!(no_payload.title, "hello");

        let owned = message.into_summary();
        assert!(owned.history.is_empty());
        assert!(owned.payload.is_some());
        assert!(owned.without_payload().payload.is_none());
    }
}
