use std::fmt::Display;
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

/// Escapes the control characters in `text`, line breaks included, so text from a message
/// can't move the cursor, recolor or rewrite the terminal. Tabs stay.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\t' {
            escaped.push_str(&format!("\\u{{{:x}}}", u32::from(c)));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Writes one line of output, escaped: every line goes through here.
fn put(out: &mut impl Write, line: impl Display) -> io::Result<()> {
    writeln!(out, "{}", escape(&line.to_string()))
}

/// Writes text that may span lines, one escaped output line per line of it.
fn put_lines(out: &mut impl Write, indent: &str, text: &str) -> io::Result<()> {
    for line in text.trim_end().split('\n') {
        put(
            out,
            format_args!("{indent}{}", line.strip_suffix('\r').unwrap_or(line)),
        )?;
    }
    Ok(())
}

fn json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("API types always serialize")
}

/// One line per message: id, status, last update, source and title.
pub fn list(out: &mut impl Write, messages: &[Message]) -> io::Result<()> {
    if messages.is_empty() {
        return put(out, "No messages.");
    }
    let rows: Vec<_> = messages
        .iter()
        .map(|message| (escape(&message.id), escape(&message.source), message))
        .collect();
    let id_width = rows
        .iter()
        .map(|row| row.0.chars().count())
        .max()
        .unwrap_or(0);
    let source_width = rows
        .iter()
        .map(|row| row.1.chars().count())
        .max()
        .unwrap_or(0);
    for (id, source, message) in rows {
        put(
            out,
            format_args!(
                "{id:id_width$}  {:7}  {}  {source:source_width$}  {}",
                message.status.as_str(),
                when(message.updated),
                message.title,
            ),
        )?;
    }
    Ok(())
}

/// A short line for a message a command just changed.
pub fn changed(out: &mut impl Write, message: &Message) -> io::Result<()> {
    put(
        out,
        format_args!("{} v{} {}", message.id, message.version, status(message)),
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
    put(
        out,
        format_args!("{}  v{}  {}", message.id, message.version, status(message)),
    )?;
    put(out, format_args!("Title:      {}", message.title))?;
    put(out, format_args!("Source:     {}", message.source))?;
    if let Some(sender) = &message.sender {
        put(out, format_args!("From:       {}", address(sender)))?;
    }
    if !message.subscribers.is_empty() {
        put(
            out,
            format_args!("To:         {}", addresses(&message.subscribers)),
        )?;
    }
    if !message.labels.is_empty() {
        put(
            out,
            format_args!("Labels:     {}", message.labels.join(", ")),
        )?;
    }
    if let Some(review) = &message.review {
        put(out, format_args!("Review:     {}", review_line(review)))?;
    }
    if let Some(url) = &message.url {
        put(out, format_args!("URL:        {url}"))?;
    }
    put(
        out,
        format_args!(
            "Created:    {}   Updated: {}",
            when(message.created),
            when(message.updated)
        ),
    )?;

    if !message.body.is_empty() {
        put(out, "")?;
        put_lines(out, "", &message.body)?;
    }

    if !message.questions.is_empty() {
        put(out, "")?;
        put(out, "Questions:")?;
    }
    for question in &message.questions {
        let multi = if question.multi { " (several)" } else { "" };
        put(
            out,
            format_args!("  {}: {}{multi}", question.id, question.prompt),
        )?;
        if let Some(context) = &question.context {
            put_lines(out, "      ", context)?;
        }
        for choice in &question.choices {
            let mark = if question.recommended.as_ref() == Some(choice) {
                " (recommended)"
            } else {
                ""
            };
            put(out, format_args!("    - {choice}{mark}"))?;
        }
        let answer = message
            .answers
            .iter()
            .find(|answer| answer.question == question.id);
        if let Some(answer) = answer {
            let mut parts = answer.selected.clone();
            parts.extend(answer.other.iter().map(|other| format!("other: {other}")));
            parts.extend(answer.note.iter().map(|note| format!("note: {note}")));
            put(out, format_args!("    answered: {}", parts.join("; ")))?;
        }
    }

    if let Some(payload) = &message.payload {
        put(out, "")?;
        put(out, "Payload:")?;
        put_lines(out, "  ", payload.get())?;
    }

    if !message.history.is_empty() {
        put(out, "")?;
        put(out, "History:")?;
    }
    for entry in &message.history {
        put(out, format_args!("  {}", history_line(entry)))?;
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
            let what = match repo {
                Some(repo) => format!("diff {scope} in {repo}"),
                None => format!("diff {scope}"),
            };
            (what, terminal.as_deref())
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
        HistoryEvent::Delivered {
            to,
            reply,
            ok,
            attempt,
            error,
            retry_at,
        } => {
            let what = if *reply { "reply " } else { "" };
            let mut line = format!("{what}to {to}");
            if *attempt > 1 {
                line.push_str(&format!(" (attempt {attempt})"));
            }
            if !ok {
                line.push_str(" failed");
                if let Some(error) = error {
                    line.push_str(&format!(": {error}"));
                }
                match retry_at {
                    Some(at) => line.push_str(&format!("; retrying at {}", when(*at))),
                    None => line.push_str("; given up"),
                }
            }
            line
        }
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
            "subscribers": [{ "kind": "user" }],
            "title": "Deploy failed", "body": "It broke.\n", "url": "https://ci.example/1",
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
        assert!(
            text.contains("URL:        https://ci.example/1\n"),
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

    const HOSTILE: &str = "a\u{1b}[2J\rb\u{9b}c\u{7f}";
    const ESCAPED: &str = "a\\u{1b}[2J\\u{d}b\\u{9b}c\\u{7f}";

    fn hostile() -> Message {
        serde_json::from_value(json!({
            "id": "msg_x", "version": 1, "status": "pending", "source": HOSTILE,
            "title": format!("{HOSTILE}\nInjected: line"),
            "body": format!("one {HOSTILE}\r\ntwo\n"),
            "labels": [HOSTILE],
            "questions": [{ "id": "q1", "prompt": HOSTILE, "context": HOSTILE, "choices": [HOSTILE] }],
            "answers": [{ "question": "q1", "selected": [HOSTILE], "note": HOSTILE }],
            "payload": { "s": HOSTILE },
            "history": [{ "at": "2026-01-02T03:04:05Z", "version": 1, "event": "replied",
                          "reply": { "in_reply_to": "msg_x", "from": { "kind": "user" },
                                     "text": HOSTILE, "reply_to": "x" } }],
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:05Z"
        }))
        .unwrap()
    }

    fn assert_inert(text: &str) {
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(text.contains(ESCAPED), "{text}");
    }

    #[test]
    fn list_and_show_escape_control_characters() {
        let message = hostile();
        let mut out = Vec::new();
        list(&mut out, std::slice::from_ref(&message)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_inert(&text);
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("\\u{a}Injected: line"), "{text}");

        let mut out = Vec::new();
        show(&mut out, &message).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_inert(&text);
        assert!(text.contains(&format!("\none {ESCAPED}\ntwo\n")), "{text}");
        assert!(!text.contains("\nInjected"), "{text}");
    }

    #[test]
    fn show_keeps_every_digit_of_the_payload() {
        let mut message = hostile();
        message.payload = Some(
            hc_inbox_proto::Payload::from_json("{\n  \"n\": 18446744073709551617.50\n}").unwrap(),
        );
        let mut out = Vec::new();
        show(&mut out, &message).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("Payload:\n  {\n    \"n\": 18446744073709551617.50\n  }\n"),
            "{text}"
        );
    }
}
