use std::fmt::Display;
use std::io::{self, Write};

use hc_inbox_proto::{Address, HistoryEntry, HistoryEvent, Message, ReviewRequest};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use pulldown_cmark::{Event, Options, Parser, Tag};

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
    if let Some(linear) = &message.linear {
        let state = if linear.linked { "tracked" } else { "unlinked" };
        put(
            out,
            format_args!("Linear:     {} ({state}) {}", linear.identifier, linear.url),
        )?;
    } else if message.notify_on_linear {
        put(out, "Linear:     notify sender when tracked")?;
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
        for (index, choice) in question.choices.iter().enumerate() {
            let mark = if question.recommended.as_ref() == Some(choice) {
                " (recommended)"
            } else {
                ""
            };
            put(out, format_args!("    {}. {choice}{mark}", index + 1))?;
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
    };
    match terminal {
        Some(terminal) => format!("{what}, for {terminal}"),
        None => what,
    }
}

fn history_line(entry: &HistoryEntry) -> String {
    format!(
        "v{:<3} {}  {:9} {}",
        entry.version,
        when(entry.at),
        entry.event.name(),
        history_detail(entry)
    )
    .trim_end()
    .to_string()
}

fn history_detail(entry: &HistoryEntry) -> String {
    match &entry.event {
        HistoryEvent::Created => String::new(),
        HistoryEvent::Updated { ops } => ops.iter().map(json).collect::<Vec<_>>().join(" "),
        HistoryEvent::Forwarded { to, rule } => match rule {
            Some(rule) => format!("to {to} by rule {rule}"),
            None => format!("to {to}"),
        },
        HistoryEvent::Answered {
            answers,
            done,
            dismissed,
        } => {
            let done = match (done, dismissed) {
                (_, true) => " (dismissed)",
                (true, false) => " (done)",
                (false, false) => "",
            };
            format!("{}{done}", json(answers))
        }
        HistoryEvent::Replied { reply } => {
            let text = reply.text.as_deref().unwrap_or("");
            format!("from {}: {text}", reply.from)
        }
        HistoryEvent::Linear { issue } => {
            let verb = if issue.linked { "tracked" } else { "unlinked" };
            format!("{verb} {} ({})", issue.identifier, issue.url)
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
    }
}

/// Escapes plain text from a message so it stays one run of inline text in Markdown: no
/// emphasis, links or HTML, and, where a line starts with it, no list item, rule, heading or
/// code block. `|` is left to [`row`].
fn md(text: &str) -> String {
    let rest = text.trim_start_matches([' ', '\t']);
    let mut escaped: String = text[..text.len() - rest.len()]
        .chars()
        .map(|c| format!("&#{};", u32::from(c)))
        .collect();
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let marker = match rest[digits..].chars().next() {
        Some('.' | ')') if digits > 0 => Some(digits),
        Some('-' | '+' | '=') if digits == 0 => Some(0),
        _ => None,
    };
    for (at, c) in rest.char_indices() {
        if Some(at) == marker
            || matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '~' | '&' | '!'
            )
        {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Writes Markdown from a message as a block quote, so a block it leaves open, such as a
/// code fence, ends with the quote instead of taking in what follows.
fn quote(out: &mut impl Write, markdown: &str, html: Html) -> io::Result<()> {
    match html {
        Html::Kept => put_lines(out, "> ", markdown),
        Html::AsText => put_lines(out, "> ", &markdown.replace('<', "&lt;")),
    }
}

/// What to do with the `<` in the Markdown of a message.
#[derive(Clone, Copy)]
enum Html {
    Kept,
    /// Every `<` is written as `&lt;`, inside code too, so none of it can be raw HTML.
    AsText,
}

/// Turning raw HTML into text takes a parse of the whole document for each HTML block that
/// takes in the ones after it, so after this many the document is written with [`Html::AsText`].
const HTML_PASSES: usize = 8;

/// Writes the `<` that opens each piece of raw HTML in `markdown` as `&lt;`, as an unclosed
/// `<!--` would hide the rest of the rendered page. What follows an HTML block's opening line
/// may parse as something else once the block is text, so it parses again until no raw HTML
/// is left, or gives up after [`HTML_PASSES`] parses.
fn without_raw_html(markdown: &str) -> Option<String> {
    let mut text = markdown.to_string();
    for _ in 0..HTML_PASSES {
        let html_at: Vec<usize> = Parser::new_ext(&text, Options::ENABLE_TABLES)
            .into_offset_iter()
            .filter(|(event, _)| {
                matches!(event, Event::Start(Tag::HtmlBlock) | Event::InlineHtml(_))
            })
            .filter_map(|(_, range)| text[range.clone()].find('<').map(|at| range.start + at))
            .collect();
        if html_at.is_empty() {
            return Some(text);
        }
        for at in html_at.into_iter().rev() {
            text.replace_range(at..=at, "&lt;");
        }
    }
    None
}

/// A link to `url` that shows it. The destination escapes the characters that would end the
/// link, and writes `&` as `&amp;`, so an entity such as `&amp;` in the URL is kept as
/// written; GitHub decodes it even after a backslash.
fn link(url: &str) -> String {
    let mut destination = String::with_capacity(url.len());
    for c in url.chars() {
        match c {
            '&' => destination.push_str("&amp;"),
            '\\' | '<' | '>' => {
                destination.push('\\');
                destination.push(c);
            }
            _ => destination.push(c),
        }
    }
    format!("[{}](<{destination}>)", md(url))
}

/// A table row, with each `|` in the cells escaped so it can't end a cell early.
fn row(cells: &[String]) -> String {
    let cells: Vec<_> = cells.iter().map(|cell| cell.replace('|', "\\|")).collect();
    format!("| {} |", cells.join(" | "))
}

/// A run of backticks longer than any in `text`, at least `min` long, to fence it with.
fn backticks(text: &str, min: usize) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    "`".repeat(min.max(longest + 1))
}

fn code(text: &str) -> String {
    let ticks = backticks(text, 1);
    let pad = if text.starts_with('`') || text.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{text}{pad}{ticks}")
}

/// The messages as a Markdown table, with the same columns as [`list`].
pub fn list_markdown(out: &mut impl Write, messages: &[Message]) -> io::Result<()> {
    if messages.is_empty() {
        return put(out, "_No messages._");
    }
    put(out, "| ID | Status | Updated | Source | Title |")?;
    put(out, "| --- | --- | --- | --- | --- |")?;
    for message in messages {
        put(
            out,
            row(&[
                code(&message.id),
                md(&status(message)),
                when(message.updated),
                md(&message.source),
                md(&message.title),
            ]),
        )?;
    }
    Ok(())
}

/// The message as a Markdown document. Raw HTML from its body and context is found in the
/// whole document as written, quotes and escapes included, so it parses as it will render.
pub fn show_markdown(out: &mut impl Write, message: &Message) -> io::Result<()> {
    let mut document = Vec::new();
    write_show_markdown(&mut document, message, Html::Kept)?;
    let document = String::from_utf8(document).expect("rendered from strings");
    match without_raw_html(&document) {
        Some(document) => out.write_all(document.as_bytes()),
        None => write_show_markdown(out, message, Html::AsText),
    }
}

fn write_show_markdown(out: &mut impl Write, message: &Message, html: Html) -> io::Result<()> {
    put(out, format_args!("# {}", md(&message.title)))?;
    put(out, "")?;
    put(out, format_args!("- **ID:** {}", code(&message.id)))?;
    put(out, format_args!("- **Version:** {}", message.version))?;
    put(out, format_args!("- **Status:** {}", md(&status(message))))?;
    put(out, format_args!("- **Source:** {}", md(&message.source)))?;
    if let Some(url) = &message.url {
        put(out, format_args!("- **URL:** {}", link(url)))?;
    }
    if let Some(sender) = &message.sender {
        put(out, format_args!("- **From:** {}", md(&address(sender))))?;
    }
    if !message.subscribers.is_empty() {
        put(
            out,
            format_args!("- **To:** {}", md(&addresses(&message.subscribers))),
        )?;
    }
    if !message.labels.is_empty() {
        let labels: Vec<_> = message.labels.iter().map(|label| code(label)).collect();
        put(out, format_args!("- **Labels:** {}", labels.join(", ")))?;
    }
    if let Some(review) = &message.review {
        put(
            out,
            format_args!("- **Review:** {}", md(&review_line(review))),
        )?;
    }
    if let Some(linear) = &message.linear {
        let state = if linear.linked { "tracked" } else { "unlinked" };
        put(
            out,
            format_args!(
                "- **Linear:** {} ({state}) — {}",
                md(&linear.identifier),
                link(&linear.url)
            ),
        )?;
    }
    put(
        out,
        format_args!("- **Created:** {}", when(message.created)),
    )?;
    put(
        out,
        format_args!("- **Updated:** {}", when(message.updated)),
    )?;

    if !message.body.trim().is_empty() {
        put(out, "")?;
        put(out, "## Body")?;
        put(out, "")?;
        quote(out, &message.body, html)?;
    }

    if !message.questions.is_empty() {
        put(out, "")?;
        put(out, "## Questions")?;
    }
    for question in &message.questions {
        let multi = if question.multi { " _(several)_" } else { "" };
        put(out, "")?;
        put(
            out,
            format_args!("### {}: {}{multi}", md(&question.id), md(&question.prompt)),
        )?;
        if let Some(context) = &question.context {
            put(out, "")?;
            quote(out, context, html)?;
        }
        let answer = message
            .answers
            .iter()
            .find(|answer| answer.question == question.id);
        if !question.choices.is_empty() {
            put(out, "")?;
        }
        for (index, choice) in question.choices.iter().enumerate() {
            let mark = if question.recommended.as_ref() == Some(choice) {
                " _(recommended)_"
            } else {
                ""
            };
            let check = match answer {
                Some(answer) if answer.selected.contains(choice) => "[x] ",
                Some(_) => "[ ] ",
                None => "",
            };
            put(
                out,
                format_args!("{}. {check}{}{mark}", index + 1, md(choice)),
            )?;
        }
        if let Some(answer) = answer {
            if let Some(other) = &answer.other {
                put(out, "")?;
                put(out, format_args!("**Other:** {}", md(other)))?;
            }
            if let Some(note) = &answer.note {
                put(out, "")?;
                put(out, format_args!("**Note:** {}", md(note)))?;
            }
        }
    }

    if let Some(payload) = &message.payload {
        let fence = backticks(payload.get(), 3);
        put(out, "")?;
        put(out, "## Payload")?;
        put(out, "")?;
        put(out, format_args!("{fence}json"))?;
        put_lines(out, "", payload.get())?;
        put(out, fence)?;
    }

    if !message.history.is_empty() {
        put(out, "")?;
        put(out, "## History")?;
        put(out, "")?;
        put(out, "| Version | At | Event | Detail |")?;
        put(out, "| --- | --- | --- | --- |")?;
    }
    for entry in &message.history {
        put(
            out,
            row(&[
                format!("v{}", entry.version),
                when(entry.at),
                entry.event.name().to_string(),
                md(&history_detail(entry)),
            ]),
        )?;
    }
    Ok(())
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
            text.contains("    1. Roll back (recommended)\n    2. Wait\n"),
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
    fn markdown_list_is_a_table_that_untrusted_text_cannot_break() {
        let mut message = hostile();
        message.title = "a | b `c` *d*\nnext".to_string();
        let mut out = Vec::new();
        list_markdown(&mut out, &[message]).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert_eq!(lines[0], "| ID | Status | Updated | Source | Title |");
        assert!(lines[2].starts_with("| `msg_x` | pending | "), "{text}");
        assert!(
            lines[2].ends_with(" | a \\| b \\`c\\` \\*d\\*\\u{a}next |"),
            "{text}"
        );

        let mut out = Vec::new();
        list_markdown(&mut out, &[]).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "_No messages._\n");
    }

    #[test]
    fn markdown_show_is_a_document() {
        let message: Message = serde_json::from_value(json!({
            "id": "msg_x", "version": 2, "status": "done", "resolution": "answered",
            "source": "cli", "sender": { "kind": "hc", "address": "t12", "name": "fix-login" },
            "subscribers": [{ "kind": "user" }], "labels": ["ops"],
            "url": "https://ci.example/1?a=<b>&x",
            "title": "Deploy *failed*", "body": "It **broke**.\n",
            "questions": [{ "id": "q1", "prompt": "Roll back?", "context": "See `log`.",
                            "choices": ["Roll back", "Wait"], "recommended": "Roll back" }],
            "answers": [{ "question": "q1", "selected": ["Wait"], "note": "after 5pm" }],
            "payload": { "s": "``` x" },
            "history": [
                { "at": "2026-01-02T03:04:05Z", "version": 1, "event": "created" },
                { "at": "2026-01-02T03:04:06Z", "version": 2, "event": "updated",
                  "ops": [{ "set_status": "pending" }] }
            ],
            "created": "2026-01-02T03:04:05Z", "updated": "2026-01-02T03:04:06Z"
        }))
        .unwrap();
        let mut out = Vec::new();
        show_markdown(&mut out, &message).unwrap();
        let text = String::from_utf8(out).unwrap();
        for expected in [
            "# Deploy \\*failed\\*\n\n- **ID:** `msg_x`\n- **Version:** 2\n",
            "- **Status:** done (answered)\n",
            "- **From:** hc:t12 (fix-login)\n",
            "- **URL:** [https://ci.example/1?a=\\<b\\>\\&x](<https://ci.example/1?a=\\<b\\>&amp;x>)\n",
            "- **Labels:** `ops`\n",
            "## Body\n\n> It **broke**.\n",
            "### q1: Roll back?\n\n> See `log`.\n\n1. [ ] Roll back _(recommended)_\n2. [x] Wait\n",
            "**Note:** after 5pm\n",
            "## Payload\n\n````json\n{\"s\":\"``` x\"}\n````\n",
            "| v1 | 2026-01-0",
            " | updated | {\"set\\_status\":\"pending\"} |\n",
        ] {
            assert!(text.contains(expected), "{expected:?} not in:\n{text}");
        }
    }

    /// The top-level blocks of `markdown` as GitHub would parse them, each as its kind and its
    /// text; the items of a top-level list count as blocks.
    fn blocks(markdown: &str) -> Vec<(&'static str, String)> {
        use pulldown_cmark::{Event, Options, Parser, Tag};
        let mut blocks = Vec::new();
        let mut depth = 0;
        let mut in_list = false;
        for event in Parser::new_ext(markdown, Options::ENABLE_TABLES) {
            match event {
                Event::Start(tag) => {
                    let kind = match tag {
                        Tag::Heading { .. } => "heading",
                        Tag::Paragraph => "paragraph",
                        Tag::BlockQuote(_) => "quote",
                        Tag::CodeBlock(_) => "code",
                        Tag::HtmlBlock => "html",
                        Tag::Table(_) => "table",
                        Tag::List(_) => "list",
                        Tag::Item => "item",
                        _ => "inline",
                    };
                    if depth == 0 && kind == "list" {
                        in_list = true;
                    } else if depth == 0 || (depth == 1 && in_list && kind == "item") {
                        blocks.push((kind, String::new()));
                    }
                    depth += 1;
                }
                Event::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        in_list = false;
                    }
                }
                Event::Rule if depth == 0 => blocks.push(("rule", String::new())),
                Event::Text(text) | Event::Code(text) | Event::Html(text) => {
                    if let Some(block) = blocks.last_mut() {
                        block.1.push_str(&text);
                    }
                }
                _ => {}
            }
        }
        blocks
    }

    #[test]
    fn markdown_from_a_message_cannot_swallow_or_restyle_what_follows() {
        let choices = [
            "---",
            "+ Another",
            "1. First",
            "2) Second",
            "  indented",
            "===",
        ];
        for body in [
            "Notes <!--",
            "```\nunclosed",
            "<div>\n\nstill html",
            "- a\n\n  b",
        ] {
            let mut message = hostile();
            message.body = body.to_string();
            message.questions[0].prompt = "Pick".to_string();
            message.questions[0].context = Some("~~~\n<!--".to_string());
            message.questions[0].choices = choices.map(String::from).to_vec();
            message.answers.clear();
            let mut out = Vec::new();
            show_markdown(&mut out, &message).unwrap();
            let text = String::from_utf8(out).unwrap();
            let blocks = blocks(&text);
            let kinds: Vec<_> = blocks.iter().map(|block| block.0).collect();
            let headings: Vec<_> = blocks
                .iter()
                .filter(|block| block.0 == "heading")
                .map(|block| block.1.as_str())
                .skip(1)
                .collect();
            assert_eq!(
                headings,
                ["Body", "Questions", "q1: Pick", "Payload", "History"],
                "{body:?}: {kinds:?}\n{text}"
            );
            let items: Vec<_> = blocks
                .iter()
                .filter(|block| block.0 == "item")
                .map(|block| block.1.as_str())
                .collect();
            assert!(items.ends_with(&choices), "{body:?}: {items:?}\n{text}");
            assert!(!kinds.contains(&"rule"), "{body:?}: {kinds:?}\n{text}");
            assert_eq!(kinds.last(), Some(&"table"), "{body:?}: {kinds:?}\n{text}");
        }
    }

    #[test]
    fn raw_html_from_a_message_renders_as_text() {
        let bodies = [
            "<!--",
            "<div><!--",
            "Notes\n\n<!--\nmore",
            "a <!-- b",
            "<div>\n```\n<!--",
        ];
        for body in bodies {
            let mut message = hostile();
            message.body = body.to_string();
            message.questions[0].context = Some(format!("Context\n\n\t{body}"));
            let mut out = Vec::new();
            show_markdown(&mut out, &message).unwrap();
            let text = String::from_utf8(out).unwrap();
            let mut html = String::new();
            pulldown_cmark::html::push_html(
                &mut html,
                Parser::new_ext(&text, Options::ENABLE_TABLES),
            );
            assert!(!html.contains("<!--"), "{body:?}:\n{html}");
            assert!(!html.contains("<div>"), "{body:?}:\n{html}");
            assert!(html.contains("&lt;!--"), "{body:?}:\n{html}");
            for heading in ["Questions", "Payload", "History"] {
                assert!(
                    html.contains(&format!("<h2>{heading}</h2>")),
                    "{body:?}: no {heading}:\n{html}"
                );
            }
            assert!(html.contains("<table>"), "{body:?}:\n{html}");
        }
    }

    fn render(message: &Message) -> (String, String) {
        let mut out = Vec::new();
        show_markdown(&mut out, message).unwrap();
        let text = String::from_utf8(out).unwrap();
        let mut html = String::new();
        pulldown_cmark::html::push_html(&mut html, Parser::new_ext(&text, Options::ENABLE_TABLES));
        (text, html)
    }

    #[test]
    fn a_link_goes_to_the_url_it_shows() {
        use pulldown_cmark::{Event, Tag};
        for url in [
            "https://example.org/search?query=AT&amp;T",
            "https://x.y/a&#47;b?c=1&d=2",
            r"https://x.y/<a>\b c",
            "https://x.y/[a](b)*_`",
        ] {
            let mut destinations = Vec::new();
            let mut label = String::new();
            let markdown = link(url);
            for event in Parser::new(&markdown) {
                match event {
                    Event::Start(Tag::Link { dest_url, .. }) => destinations.push(dest_url),
                    Event::Text(text) => label.push_str(&text),
                    _ => {}
                }
            }
            assert_eq!(destinations, [url.into()], "{markdown}");
            assert_eq!(label, url, "{markdown}");
        }
    }

    #[test]
    fn many_unclosed_html_blocks_take_a_bounded_number_of_parses() {
        let few = "`<b>`\n\n".to_string() + &"<!--\n\n".repeat(HTML_PASSES - 1);
        let many = "`<b>`\n\n".to_string() + &"<!--\n\n".repeat(10_000);
        for (body, html_as_text) in [(few, false), (many, true)] {
            let mut message = hostile();
            message.body = body;
            let mut document = Vec::new();
            write_show_markdown(&mut document, &message, Html::Kept).unwrap();
            let document = String::from_utf8(document).unwrap();
            assert_eq!(without_raw_html(&document).is_none(), html_as_text);

            let (text, html) = render(&message);
            assert!(!html.contains("<!--"), "{html}");
            assert!(html.contains("<h2>History</h2>"), "{html}");
            let code = if html_as_text {
                "> `&lt;b>`\n"
            } else {
                "> `<b>`\n"
            };
            assert!(text.contains(code), "{text}");
        }
    }

    #[test]
    fn markdown_in_a_message_keeps_its_code_and_autolinks() {
        assert_eq!(
            without_raw_html("`<b>` <https://x.y> **<i>a</i>**\n\n```\n<!--\n```\n").unwrap(),
            "`<b>` <https://x.y> **&lt;i>a&lt;/i>**\n\n```\n<!--\n```\n"
        );
    }

    #[test]
    fn markdown_escapes_control_characters() {
        let message = hostile();
        let md_escaped = ESCAPED.replace('[', "\\[");
        let mut out = Vec::new();
        list_markdown(&mut out, std::slice::from_ref(&message)).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(text.contains(&md_escaped), "{text}");

        let mut out = Vec::new();
        show_markdown(&mut out, &message).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_inert(&text);
        assert!(text.contains(&md_escaped), "{text}");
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
