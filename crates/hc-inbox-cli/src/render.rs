use std::io::{self, Write};

use hc_inbox_proto::{Address, HistoryEntry, HistoryEvent, Message, ReviewRequest};
use jiff::Timestamp;
use jiff::tz::TimeZone;

fn when(at: Timestamp) -> String {
    at.to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string()
}

fn addresses(addresses: &[Address]) -> String {
    addresses.iter().map(address).collect::<Vec<_>>().join(", ")
}

fn address(address: &Address) -> String {
    match &address.name {
        Some(name) => format!("{address} ({name})"),
        None => address.to_string(),
    }
}

fn json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("API types always serialize")
}

/// One line per message: id, status, last update, source and title.
pub fn list(out: &mut impl Write, messages: &[Message]) -> io::Result<()> {
    if messages.is_empty() {
        return writeln!(out, "No messages.");
    }
    let id_width = messages.iter().map(|m| m.id.len()).max().unwrap_or(0);
    let source_width = messages.iter().map(|m| m.source.len()).max().unwrap_or(0);
    for message in messages {
        writeln!(
            out,
            "{:id_width$}  {:7}  {}  {:source_width$}  {}",
            message.id,
            message.status.as_str(),
            when(message.updated),
            message.source,
            message.title,
        )?;
    }
    Ok(())
}

/// A short line for a message a command just changed.
pub fn changed(out: &mut impl Write, message: &Message) -> io::Result<()> {
    writeln!(
        out,
        "{} v{} {}",
        message.id,
        message.version,
        status(message)
    )
}

fn status(message: &Message) -> String {
    match message.resolution {
        Some(resolution) => format!(
            "{} ({})",
            message.status,
            json(&resolution).trim_matches('"')
        ),
        None => message.status.to_string(),
    }
}

pub fn show(out: &mut impl Write, message: &Message) -> io::Result<()> {
    writeln!(
        out,
        "{}  v{}  {}",
        message.id,
        message.version,
        status(message)
    )?;
    writeln!(out, "Title:      {}", message.title)?;
    writeln!(out, "Source:     {}", message.source)?;
    if let Some(sender) = &message.sender {
        writeln!(out, "From:       {}", address(sender))?;
    }
    if !message.recipients.is_empty() {
        writeln!(out, "To:         {}", addresses(&message.recipients))?;
    }
    if !message.labels.is_empty() {
        writeln!(out, "Labels:     {}", message.labels.join(", "))?;
    }
    if let Some(review) = &message.review {
        writeln!(out, "Review:     {}", review_line(review))?;
    }
    writeln!(
        out,
        "Created:    {}   Updated: {}",
        when(message.created),
        when(message.updated)
    )?;

    if !message.body.is_empty() {
        writeln!(out)?;
        writeln!(out, "{}", message.body.trim_end())?;
    }

    if !message.questions.is_empty() {
        writeln!(out)?;
        writeln!(out, "Questions:")?;
    }
    for question in &message.questions {
        let multi = if question.multi { " (several)" } else { "" };
        writeln!(out, "  {}: {}{multi}", question.id, question.prompt)?;
        if let Some(context) = &question.context {
            for line in context.lines() {
                writeln!(out, "      {line}")?;
            }
        }
        for choice in &question.choices {
            let mark = if question.recommended.as_ref() == Some(choice) {
                " (recommended)"
            } else {
                ""
            };
            writeln!(out, "    - {choice}{mark}")?;
        }
        let answer = message
            .answers
            .iter()
            .find(|answer| answer.question == question.id);
        if let Some(answer) = answer {
            let mut parts = answer.selected.clone();
            parts.extend(answer.other.iter().map(|other| format!("other: {other}")));
            parts.extend(answer.note.iter().map(|note| format!("note: {note}")));
            writeln!(out, "    answered: {}", parts.join("; "))?;
        }
    }

    if let Some(payload) = &message.payload {
        writeln!(out)?;
        writeln!(out, "Payload:")?;
        let pretty = payload
            .to_value()
            .ok()
            .and_then(|value| serde_json::to_string_pretty(&value).ok())
            .unwrap_or_else(|| payload.get().to_string());
        for line in pretty.lines() {
            writeln!(out, "  {line}")?;
        }
    }

    if !message.history.is_empty() {
        writeln!(out)?;
        writeln!(out, "History:")?;
    }
    for entry in &message.history {
        writeln!(out, "  {}", history_line(entry))?;
    }
    Ok(())
}

fn review_line(review: &ReviewRequest) -> String {
    let (what, terminal) = match review {
        ReviewRequest::File { path, terminal } => (format!("file {path}"), terminal.as_deref()),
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
            let scope = match (base, commit, pr) {
                (Some(base), _, _) => format!("since {base}"),
                (_, Some(commit), _) => format!("commit {commit}"),
                (_, _, Some(pr)) => format!("PR {pr}"),
                _ if *staged => "staged".to_string(),
                _ if *unstaged => "unstaged".to_string(),
                _ if *uncommitted => "uncommitted".to_string(),
                _ => String::new(),
            };
            (format!("diff {scope} in {repo}"), terminal.as_deref())
        }
        ReviewRequest::Last { terminal, session } => {
            let session = session
                .as_ref()
                .map(|session| format!(" ({session})"))
                .unwrap_or_default();
            (format!("last turn{session}"), Some(terminal.as_str()))
        }
    };
    match terminal {
        Some(terminal) => format!("{what}, for {terminal}"),
        None => what,
    }
}

fn history_line(entry: &HistoryEntry) -> String {
    let detail = match &entry.event {
        HistoryEvent::Created => String::new(),
        HistoryEvent::Updated { ops } => ops.iter().map(json).collect::<Vec<_>>().join(" "),
        HistoryEvent::Forwarded { to, rule } => match rule {
            Some(rule) => format!("to {to} by rule {rule}"),
            None => format!("to {to}"),
        },
        HistoryEvent::Answered { answers, done } => {
            let done = if *done { " (done)" } else { "" };
            format!("{}{done}", json(answers))
        }
        HistoryEvent::Replied { reply } => {
            let text = reply.text.as_deref().unwrap_or("");
            format!("from {}: {text}", reply.from)
        }
        HistoryEvent::Delivered { to, ok, error } => match (ok, error) {
            (true, _) => format!("to {to}"),
            (false, Some(error)) => format!("to {to} failed: {error}"),
            (false, None) => format!("to {to} failed"),
        },
    };
    format!(
        "v{:<3} {}  {:9} {detail}",
        entry.version,
        when(entry.at),
        entry.event.name()
    )
    .trim_end()
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn show_lists_questions_answers_and_history() {
        let message: Message = serde_json::from_value(json!({
            "id": "msg_x", "version": 2, "status": "pending", "source": "cli",
            "sender": { "kind": "hc", "address": "t12", "name": "fix-login" },
            "recipients": [{ "kind": "user" }],
            "title": "Deploy failed", "body": "It broke.\n",
            "questions": [{ "id": "q1", "prompt": "Roll back?", "choices": ["Roll back", "Wait"],
                            "recommended": "Roll back" }],
            "answers": [{ "question": "q1", "selected": ["Wait"], "note": "after 5pm" }],
            "review": { "kind": "diff", "repo": "/r", "base": "main", "terminal": "t12" },
            "history": [
                { "at": "2026-01-02T03:04:05Z", "version": 1, "event": "created" },
                { "at": "2026-01-02T03:04:06Z", "version": 2, "event": "updated",
                  "ops": [{ "set_status": "pending" }] }
            ],
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:06Z"
        }))
        .unwrap();
        let mut out = Vec::new();
        show(&mut out, &message).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("msg_x  v2  pending\n"), "{text}");
        assert!(text.contains("From:       hc:t12 (fix-login)\n"), "{text}");
        assert!(
            text.contains("Review:     diff since main in /r, for t12\n"),
            "{text}"
        );
        assert!(text.contains("\nIt broke.\n"), "{text}");
        assert!(
            text.contains("    - Roll back (recommended)\n    - Wait\n"),
            "{text}"
        );
        assert!(
            text.contains("    answered: Wait; note: after 5pm\n"),
            "{text}"
        );
        assert!(
            text.contains("updated   {\"set_status\":\"pending\"}\n"),
            "{text}"
        );
    }
}
