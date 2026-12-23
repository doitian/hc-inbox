use serde::{Deserialize, Serialize};

use crate::model::{Address, Message, Question, Resolution, ReviewRequest, Status};

/// One `PATCH` operation. A request's operations apply together or not at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    AddSubscriber(Address),
    RemoveSubscriber(Address),
    /// Adds the recipients and delivers the message without changing its status or resolution.
    Forward {
        to: Vec<Address>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Gets the next free `qN` id when its id is empty.
    AddQuestion(Question),
    RemoveQuestion(String),
    /// Any status other than `done` clears the resolution.
    SetStatus(Status),
    /// Needs the status to be `done` once all operations are applied.
    SetResolution(Resolution),
    SetTitle(String),
    SetBody(String),
    AddLabel(String),
    RemoveLabel(String),
    SetReview(Option<ReviewRequest>),
    SetNotifyOnLinear(bool),
}

impl Message {
    /// Applies `ops` in order. On an error the message may be half changed, so apply them to a copy.
    pub fn apply(&mut self, ops: &[Op]) -> Result<(), String> {
        for op in ops {
            self.apply_one(op)?;
        }
        if self.resolution.is_some() && self.status != Status::Done {
            return Err("a resolution needs status done".into());
        }
        Ok(())
    }

    fn apply_one(&mut self, op: &Op) -> Result<(), String> {
        match op {
            Op::AddSubscriber(address) => self.add_subscriber(address)?,
            Op::RemoveSubscriber(address) => {
                self.subscribers
                    .retain(|subscriber| !subscriber.same_target(address));
            }
            Op::Forward { to, .. } => {
                if to.is_empty() {
                    return Err("forward needs a recipient".into());
                }
                for address in to {
                    self.add_subscriber(address)?;
                }
            }
            Op::AddQuestion(question) => self.add_question(question.clone())?,
            Op::RemoveQuestion(id) => {
                self.questions.retain(|question| &question.id != id);
                self.answers.retain(|answer| &answer.question != id);
            }
            Op::SetStatus(status) => {
                self.status = *status;
                if *status != Status::Done {
                    self.resolution = None;
                }
            }
            Op::SetResolution(Resolution::Forwarded) => {
                return Err(
                    "use the forward operation instead of setting resolution forwarded".into(),
                );
            }
            Op::SetResolution(resolution) => self.resolution = Some(*resolution),
            Op::SetTitle(title) => {
                if title.trim().is_empty() {
                    return Err("the title is empty".into());
                }
                self.title = title.clone();
            }
            Op::SetBody(body) => self.body = body.clone(),
            Op::AddLabel(label) => {
                if label.is_empty() {
                    return Err("the label is empty".into());
                }
                if !self.labels.contains(label) {
                    self.labels.push(label.clone());
                }
            }
            Op::RemoveLabel(label) => self.labels.retain(|old| old != label),
            Op::SetReview(review) => {
                if let Some(review) = review {
                    review.validate()?;
                }
                self.review = review.clone();
            }
            Op::SetNotifyOnLinear(notify) => self.notify_on_linear = *notify,
        }
        Ok(())
    }

    fn add_subscriber(&mut self, address: &Address) -> Result<(), String> {
        address.validate()?;
        if !self.has_subscriber(address) {
            self.subscribers.push(address.clone());
        }
        Ok(())
    }

    pub fn add_question(&mut self, mut question: Question) -> Result<(), String> {
        if question.prompt.trim().is_empty() {
            return Err("the question has no prompt".into());
        }
        if let Some(recommended) = &question.recommended
            && !question.choices.contains(recommended)
        {
            return Err(format!("the recommended {recommended:?} is not a choice"));
        }
        if question.id.is_empty() {
            question.id = (1..)
                .map(|n| format!("q{n}"))
                .find(|id| self.question(id).is_none())
                .expect("an unused question id");
        } else if self.question(&question.id).is_some() {
            return Err(format!("question {:?} already exists", question.id));
        }
        self.questions.push(question);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AddressKind;
    use serde_json::json;

    fn message() -> Message {
        serde_json::from_value(json!({
            "id": "msg_x", "version": 3, "status": "new", "source": "api", "title": "t",
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap()
    }

    #[test]
    fn design_patch_sample_deserializes() {
        let ops: Vec<Op> = serde_json::from_value(json!([
            { "add_subscriber": { "kind": "bot", "address": "triage" } },
            { "add_question": { "prompt": "Reply now?", "choices": ["Yes", "Draft only"] } },
            { "set_status": "pending" },
            { "set_title": "…" }, { "set_body": "…" }, { "add_label": "ci" }
        ]))
        .unwrap();
        assert_eq!(ops[2], Op::SetStatus(Status::Pending));
        assert_eq!(
            serde_json::to_value(&ops[0]).unwrap(),
            json!({ "add_subscriber": { "kind": "bot", "address": "triage" } })
        );

        let mut message = message();
        message.apply(&ops).unwrap();
        assert_eq!(message.status, Status::Pending);
        assert_eq!(message.questions[0].id, "q1");
        assert!(message.has_subscriber(&Address::new(AddressKind::Bot, "triage")));
        assert_eq!(message.labels, ["ci"]);
    }

    #[test]
    fn the_old_recipient_ops_are_unknown() {
        for op in ["add_recipient", "remove_recipient"] {
            let parsed = serde_json::from_value::<Op>(json!({ op: { "kind": "user" } }));
            assert!(parsed.is_err(), "{op} parsed");
        }
    }

    #[test]
    fn repeated_adds_are_idempotent() {
        let mut message = message();
        let ops = [
            Op::AddSubscriber(Address::user()),
            Op::AddSubscriber(Address::user()),
            Op::AddLabel("ci".into()),
            Op::AddLabel("ci".into()),
        ];
        message.apply(&ops).unwrap();
        assert_eq!(message.subscribers.len(), 1);
        assert_eq!(message.labels.len(), 1);
    }

    #[test]
    fn question_ids_fill_gaps_and_reject_duplicates() {
        let mut message = message();
        let question = |id: &str| Question {
            id: id.into(),
            prompt: "?".into(),
            context: None,
            choices: vec![],
            recommended: None,
            multi: false,
        };
        message.add_question(question("q2")).unwrap();
        message.add_question(question("")).unwrap();
        message.add_question(question("")).unwrap();
        let ids: Vec<_> = message.questions.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, ["q2", "q1", "q3"]);
        assert!(message.add_question(question("q1")).is_err());
        let mut bad = question("");
        bad.recommended = Some("Yes".into());
        assert!(message.add_question(bad).is_err());
    }

    #[test]
    fn resolution_needs_done() {
        let mut message = message();
        assert!(
            message
                .apply(&[Op::SetResolution(Resolution::Dismissed)])
                .is_err()
        );

        let mut message = self::message();
        message
            .apply(&[
                Op::SetResolution(Resolution::Dismissed),
                Op::SetStatus(Status::Done),
            ])
            .unwrap();
        assert_eq!(message.resolution, Some(Resolution::Dismissed));

        message.apply(&[Op::SetStatus(Status::Pending)]).unwrap();
        assert_eq!(message.resolution, None);
    }

    #[test]
    fn invalid_values_are_rejected() {
        let mut message = message();
        assert!(message.apply(&[Op::SetTitle("  ".into())]).is_err());
        assert!(message.apply(&[Op::AddLabel(String::new())]).is_err());
        let address = Address {
            kind: AddressKind::Bot,
            address: None,
            name: None,
        };
        assert!(message.apply(&[Op::AddSubscriber(address)]).is_err());
    }
}
