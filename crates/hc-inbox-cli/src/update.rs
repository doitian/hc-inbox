use std::io::Write;

use anyhow::{Context as _, Result};
use hc_inbox_proto::client::{self, blocking};
use hc_inbox_proto::{Message, Op, PatchRequest};

pub trait Api {
    fn get(&self, id: &str) -> client::Result<Message>;
    fn patch(&self, id: &str, request: &PatchRequest) -> client::Result<Message>;
}

impl Api for blocking::Client {
    fn get(&self, id: &str) -> client::Result<Message> {
        blocking::Client::get(self, id)
    }

    fn patch(&self, id: &str, request: &PatchRequest) -> client::Result<Message> {
        blocking::Client::patch(self, id, request)
    }
}

/// Applies `ops` at `if_version`, or at the version the message has now. In that second case
/// a conflict is retried once, at the newer version, after telling `log` what changed.
pub fn patch(
    api: &impl Api,
    id: &str,
    ops: Vec<Op>,
    if_version: Option<u64>,
    log: &mut impl Write,
) -> Result<Message> {
    let read = match if_version {
        Some(_) => None,
        None => Some(api.get(id)?),
    };
    let mut request = PatchRequest {
        if_version: if_version.unwrap_or_else(|| read.as_ref().map_or(0, |m| m.version)),
        ops,
    };
    let err = match api.patch(id, &request) {
        Ok(message) => return Ok(message),
        Err(err) => err,
    };
    let Some(read) = read.filter(|_| err.is_conflict()) else {
        return Err(err.into());
    };
    let current = match err.current() {
        Some(current) => current.clone(),
        None => api.get(id)?,
    };
    writeln!(log, "{}; retrying", describe_changes(&read, &current))?;
    request.if_version = current.version;
    api.patch(id, &request)
        .with_context(|| format!("{id} changed again while updating it"))
}

/// One line naming what changed between two versions of a message.
pub fn describe_changes(before: &Message, after: &Message) -> String {
    let mut changed = Vec::new();
    if before.status != after.status {
        changed.push(format!("status {} → {}", before.status, after.status));
    }
    let fields: [(&str, bool); 11] = [
        ("resolution", before.resolution != after.resolution),
        ("title", before.title != after.title),
        ("body", before.body != after.body),
        ("subscribers", before.subscribers != after.subscribers),
        ("labels", before.labels != after.labels),
        ("questions", before.questions != after.questions),
        ("answers", before.answers != after.answers),
        ("review", before.review != after.review),
        ("linear", before.linear != after.linear),
        (
            "notify_on_linear",
            before.notify_on_linear != after.notify_on_linear,
        ),
        ("sender", before.sender != after.sender),
    ];
    changed.extend(
        fields
            .into_iter()
            .filter(|(_, differs)| *differs)
            .map(|(name, _)| name.to_string()),
    );
    let what = if changed.is_empty() {
        "its thread".to_string()
    } else {
        changed.join(", ")
    };
    format!(
        "{} changed from v{} to v{}: {what}",
        after.id, before.version, after.version
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use hc_inbox_proto::Status;
    use serde_json::json;

    use super::*;

    fn message(version: u64, status: &str) -> Message {
        serde_json::from_value(json!({
            "id": "msg_x", "version": version, "status": status, "source": "api", "title": "t",
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap()
    }

    fn conflict(current: Message) -> client::Error {
        client::Error::Api {
            status: 409,
            error: "stale".into(),
            current: Some(Box::new(current)),
        }
    }

    /// Answers `get` with version 3, then fails the first patch as if someone moved the
    /// message to pending at version 4.
    struct Racing {
        patches: RefCell<Vec<u64>>,
    }

    impl Api for Racing {
        fn get(&self, _: &str) -> client::Result<Message> {
            Ok(message(3, "new"))
        }

        fn patch(&self, _: &str, request: &PatchRequest) -> client::Result<Message> {
            self.patches.borrow_mut().push(request.if_version);
            if request.if_version == 3 {
                Err(conflict(message(4, "pending")))
            } else {
                Ok(message(request.if_version + 1, "done"))
            }
        }
    }

    #[test]
    fn a_conflict_is_retried_once_at_the_new_version() {
        let api = Racing {
            patches: RefCell::default(),
        };
        let mut log = Vec::new();
        let message = patch(
            &api,
            "msg_x",
            vec![Op::SetStatus(Status::Done)],
            None,
            &mut log,
        )
        .unwrap();
        assert_eq!(message.version, 5);
        assert_eq!(*api.patches.borrow(), [3, 4]);
        assert_eq!(
            String::from_utf8(log).unwrap(),
            "msg_x changed from v3 to v4: status new → pending; retrying\n"
        );
    }

    #[test]
    fn a_given_version_is_not_retried() {
        let api = Racing {
            patches: RefCell::default(),
        };
        let err = patch(&api, "msg_x", vec![], Some(3), &mut Vec::new()).unwrap_err();
        assert!(err.downcast_ref::<client::Error>().unwrap().is_conflict());
        assert_eq!(*api.patches.borrow(), [3]);
    }

    struct AlwaysStale;

    impl Api for AlwaysStale {
        fn get(&self, _: &str) -> client::Result<Message> {
            Ok(message(3, "new"))
        }

        fn patch(&self, _: &str, request: &PatchRequest) -> client::Result<Message> {
            Err(conflict(message(request.if_version + 1, "new")))
        }
    }

    #[test]
    fn a_second_conflict_fails() {
        let err = patch(&AlwaysStale, "msg_x", vec![], None, &mut Vec::new()).unwrap_err();
        assert_eq!(err.to_string(), "msg_x changed again while updating it");
    }
}
