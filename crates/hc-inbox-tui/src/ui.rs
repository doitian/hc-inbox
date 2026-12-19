use hc_inbox_proto::{Address, Message, ReviewRequest, Status, json};
use jiff::tz::TimeZone;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use unicode_width::UnicodeWidthChar;

use crate::app::{
    App, Connection, Focus, Mode, Outgoing, current_question, mention, title as chat_title,
};
use crate::pretty;
use crate::worker::Agent;

const HELP: &[(&str, &str)] = &[
    ("j/k ctrl-j/ctrl-k", "move"),
    (
        "enter",
        "answer the questions (←/→ move between them, tab a note)",
    ),
    (
        "r",
        "open the review in plannotator-tui (again: stop waiting)",
    ),
    ("f", "forward to an hc agent or bot"),
    ("c", "chat: send text to agents picked with @"),
    ("d", "mark done"),
    ("x", "dismiss"),
    ("p", "show the raw payload, or the body again"),
    ("a", "show triage and done too"),
    ("space/b", "scroll the message"),
    ("q", "quit"),
];

/// Message text with its control characters escaped, so a payload can't move the cursor or
/// recolor the terminal. Tabs become spaces.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

fn lines(text: &str) -> impl Iterator<Item = Line<'static>> + '_ {
    text.trim_end()
        .split('\n')
        .map(|line| Line::raw(clean(line.strip_suffix('\r').unwrap_or(line))))
}

/// A title's lines that aren't blank, split at LF, CRLF or a lone CR alike.
fn title_lines(title: &str) -> impl Iterator<Item = &str> {
    title
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

/// A title's first line, marked when more follow.
fn title_line(title: &str) -> String {
    let mut lines = title_lines(title);
    let first = clean(lines.next().unwrap_or_default());
    match lines.next() {
        Some(_) => format!("{first} …"),
        None => first,
    }
}

fn address(address: &Address) -> String {
    match &address.name {
        Some(name) => clean(&format!("{address} ({name})")),
        None => clean(&address.to_string()),
    }
}

fn status_style(status: Status) -> Style {
    match status {
        Status::New => Style::new().fg(Color::Blue),
        Status::Triage => Style::new().fg(Color::Magenta),
        Status::Pending => Style::new().fg(Color::Yellow),
        Status::Done => Style::new().fg(Color::DarkGray),
    }
}

pub fn render(frame: &mut Frame, app: &App) {
    let [main, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).areas(main);
    render_list(frame, app, list);
    render_detail(frame, app, detail);
    render_footer(frame, app, footer);
    match &app.mode {
        Mode::Normal => {}
        Mode::Help => render_help(frame),
        mode => render_prompt(frame, mode, &app.unsent),
    }
}

fn render_list(frame: &mut Frame, app: &App, area: Rect) {
    let visible = app.visible();
    let title = if app.show_all {
        format!(" All ({}) ", visible.len())
    } else {
        format!(" Pending ({}) ", visible.len())
    };
    let items: Vec<ListItem> = visible
        .iter()
        .map(|message| {
            let mut spans = Vec::new();
            if app.several() {
                spans.push(Span::styled(
                    format!("{} ", clean(app.machine_of(&message.id))),
                    Style::new().fg(Color::DarkGray),
                ));
            }
            if app.show_all {
                spans.push(Span::styled(
                    format!("{:<8}", message.status.as_str()),
                    status_style(message.status),
                ));
            }
            let open = message
                .questions
                .iter()
                .filter(|q| !message.answers.iter().any(|a| a.question == q.id))
                .count();
            let mut marks = String::new();
            if open > 0 {
                marks.push_str(&format!("?{open} "));
            }
            if message.review.is_some() {
                marks.push_str("R ");
            }
            if app.is_reviewing(&message.id) {
                marks.push_str("… ");
            }
            spans.push(Span::styled(marks, Style::new().fg(Color::Cyan)));
            spans.push(Span::raw(title_line(&message.title)));
            ListItem::new(Line::from(spans))
        })
        .collect();
    let mut state = ListState::default().with_selected(app.selected_position());
    let empty = items.is_empty();
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(title))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED));
    frame.render_stateful_widget(list, area, &mut state);
    if empty {
        let inner = area.inner(ratatui::layout::Margin::new(2, 1));
        let text = match &app.connection {
            Connection::Connecting => "Connecting…",
            Connection::Lost(_) => "Not connected",
            Connection::Live => "Nothing pending",
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::new().fg(Color::DarkGray)),
            inner,
        );
    }
}

/// With `indent`, JSON bodies and payloads show indented; without, as written (a payload
/// compact), which wraps to fewer rows. `machine` is where the message is, when the inbox
/// follows several.
fn detail_lines(
    message: &Message,
    machine: Option<&str>,
    show_payload: bool,
    indent: bool,
) -> Vec<Line<'static>> {
    let dim = Style::new().fg(Color::DarkGray);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut out: Vec<Line> = title_lines(&message.title)
        .map(|line| Line::styled(clean(line), bold))
        .collect();
    let mut state = vec![Span::styled(
        message.status.as_str(),
        status_style(message.status),
    )];
    if let Some(resolution) = message.resolution {
        let name = serde_json::to_value(resolution)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        state.push(Span::styled(format!(" ({name})"), dim));
    }
    let updated = message
        .updated
        .to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M")
        .to_string();
    state.push(Span::styled(
        format!("  v{}  {updated}  {}", message.version, clean(&message.id)),
        dim,
    ));
    out.push(Line::from(state));
    let from = message
        .sender
        .as_ref()
        .map(address)
        .unwrap_or_else(|| "unknown".into());
    let on = machine.map_or_else(String::new, |machine| format!(" on {}", clean(machine)));
    out.push(Line::styled(
        format!("from {from} via {}{on}", clean(&message.source)),
        dim,
    ));
    if !message.subscribers.is_empty() {
        let to: Vec<String> = message.subscribers.iter().map(address).collect();
        out.push(Line::styled(format!("to {}", to.join(", ")), dim));
    }
    if !message.labels.is_empty() {
        let labels: Vec<String> = message.labels.iter().map(|l| clean(l)).collect();
        out.push(Line::styled(format!("labels {}", labels.join(", ")), dim));
    }
    if let Some(review) = &message.review {
        out.push(Line::styled(
            format!("review: {}  (r opens it)", describe_review(review)),
            Style::new().fg(Color::Cyan),
        ));
    }
    if let Some(url) = &message.url {
        out.push(Line::styled(
            clean(url),
            Style::new()
                .fg(Color::Cyan)
                .add_modifier(Modifier::UNDERLINED),
        ));
    }
    if show_payload {
        out.push(Line::raw(""));
        match &message.payload {
            Some(payload) => {
                out.push(Line::styled("payload (p shows the body)", dim));
                if indent {
                    out.extend(lines(&pretty::payload(payload.get())));
                } else {
                    out.extend(lines(&json::compact(payload.get())));
                }
            }
            None => out.push(Line::styled("no payload (p shows the body)", dim)),
        }
    } else if !message.body.trim().is_empty() {
        out.push(Line::raw(""));
        match pretty::json_text(&message.body).filter(|_| indent) {
            Some(json) => out.extend(lines(&json)),
            None => out.extend(lines(&message.body)),
        }
    }
    let current = current_question(message).map(|q| q.id.clone());
    for question in &message.questions {
        out.push(Line::raw(""));
        let marker = if current.as_ref() == Some(&question.id) {
            "▶ "
        } else {
            "  "
        };
        out.push(Line::styled(
            format!(
                "{marker}{}: {}",
                clean(&question.id),
                clean(&question.prompt)
            ),
            Style::new().add_modifier(Modifier::BOLD),
        ));
        if let Some(context) = &question.context {
            out.extend(lines(context).map(|line| line.style(dim)));
        }
        for choice in &question.choices {
            let recommended = question.recommended.as_ref() == Some(choice);
            out.push(Line::raw(format!(
                "    • {}{}",
                clean(choice),
                if recommended { "  (recommended)" } else { "" }
            )));
        }
        if let Some(answer) = message.answers.iter().find(|a| a.question == question.id) {
            let mut parts: Vec<String> = answer.selected.iter().map(|s| clean(s)).collect();
            if let Some(other) = &answer.other {
                parts.push(clean(other));
            }
            let mut text = format!("    answered: {}", parts.join(", "));
            if let Some(note) = &answer.note {
                text.push_str(&format!("  (note: {})", clean(note)));
            }
            out.push(Line::styled(text, Style::new().fg(Color::Green)));
        }
    }
    out
}

fn describe_review(review: &ReviewRequest) -> String {
    let to = |terminal: &Option<String>| match terminal {
        Some(terminal) => format!(", feedback to {}", clean(terminal)),
        None => String::new(),
    };
    match review {
        ReviewRequest::File { path, terminal } => format!("file {}{}", clean(path), to(terminal)),
        ReviewRequest::Diff {
            repo,
            base,
            commit,
            pr,
            staged,
            unstaged,
            terminal,
            ..
        } => {
            let scope = if let Some(base) = base {
                format!("since {}", clean(base))
            } else if let Some(commit) = commit {
                format!("commit {}", clean(commit))
            } else if let Some(pr) = pr {
                format!("PR {pr}")
            } else if *staged {
                "staged".into()
            } else if *unstaged {
                "unstaged".into()
            } else {
                "uncommitted".into()
            };
            let of = repo
                .as_ref()
                .map(|repo| format!(" of {}", clean(repo)))
                .unwrap_or_default();
            format!("diff{of} ({scope}){}", to(terminal))
        }
        ReviewRequest::Last { terminal, .. } => {
            format!("last turn of {}", clean(terminal))
        }
    }
}

fn render_detail(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::default().borders(Borders::ALL);
    let Some(message) = app.selected() else {
        frame.render_widget(block, area);
        return;
    };
    let show_payload = app.shows_payload(&message.id);
    let width = block.inner(area).width;
    let machine = app.several().then(|| app.machine_of(&message.id));
    let mut lines = detail_lines(message, machine, show_payload, true);
    if !scrolls_through(&lines, width) {
        lines = detail_lines(message, machine, show_payload, false);
    }
    let paragraph = detail_paragraph(lines)
        .block(block)
        .scroll((app.detail_scroll, 0));
    frame.render_widget(paragraph, area);
}

fn detail_paragraph(lines: Vec<Line<'static>>) -> Paragraph<'static> {
    Paragraph::new(lines).wrap(Wrap { trim: false })
}

/// Whether every row of `lines`, wrapped to `width`, is in reach of the `u16` scroll offset.
/// A row holds at least one character, so short text needs no wrapping to tell.
fn scrolls_through(lines: &[Line<'static>], width: u16) -> bool {
    let limit = usize::from(u16::MAX);
    let most_rows: usize = lines
        .iter()
        .map(|line| {
            1 + line
                .spans
                .iter()
                .map(|span| span.content.chars().count())
                .sum::<usize>()
        })
        .sum();
    most_rows <= limit || detail_paragraph(lines.to_vec()).line_count(width) <= limit
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let (text, style) = match (&app.notice, &app.connection) {
        (Some(notice), _) => (
            clean(&notice.text),
            if notice.error {
                Style::new().fg(Color::Red)
            } else {
                Style::new().fg(Color::Green)
            },
        ),
        (None, Connection::Lost(reason)) => (
            format!("Not connected: {}; retrying", clean(reason)),
            Style::new().fg(Color::Red),
        ),
        (None, _) => (
            "enter answer  r review  f forward  c chat  d done  x dismiss  p payload  a all  ? help  q quit"
                .into(),
            Style::new().fg(Color::DarkGray),
        ),
    };
    frame.render_widget(Paragraph::new(text).style(style), area);
}

fn popup(area: Rect, height: u16) -> Rect {
    let width = area.width.saturating_sub(8).clamp(20, 90).min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height.saturating_sub(height + 2),
        width,
        height,
    }
}

fn render_help(frame: &mut Frame) {
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::styled(format!("{key:>18}  "), Style::new().fg(Color::Cyan)),
                Span::raw(*what),
            ])
        })
        .collect();
    let area = popup(frame.area(), lines.len() as u16 + 2);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" Keys ")),
        area,
    );
}

/// The most rows the chat box gives the agents to pick from, and its recipients.
const PICKER_ROWS: usize = 5;
const TO_ROWS: usize = 2;

/// `text` cut into lines at most `width` columns wide, so the box knows how many rows it takes
/// and can show the end of it, where the cursor is.
fn wrapped(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    let width = width.max(2);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    for c in text.chars() {
        let columns = c.width().unwrap_or(0);
        if used + columns > width {
            lines.push(Line::styled(std::mem::take(&mut line), style));
            used = 0;
        }
        line.push(c);
        used += columns;
    }
    lines.push(Line::styled(line, style));
    lines
}

/// A candidate to forward or send to: a bot by its name, any other agent by its terminal.
fn agent_line(agent: &Agent) -> Line<'static> {
    let mut text = match &agent.bot {
        Some(bot) => format!("@{}  bot", clean(bot)),
        None => clean(&agent.address),
    };
    let address = agent.bot.as_ref().map(|_| &agent.address);
    for part in [&agent.name, &agent.agent, &agent.place]
        .into_iter()
        .flatten()
        .chain(address)
    {
        text.push_str("  ");
        text.push_str(&clean(part));
    }
    Line::raw(text)
}

/// The rows of a list shown in `rows` lines: a window that always holds `cursor`.
pub fn window(len: usize, cursor: usize, rows: usize) -> std::ops::Range<usize> {
    let rows = rows.max(1).min(len);
    let start = (cursor + 1).saturating_sub(rows).min(len - rows);
    start..start + rows
}

fn render_prompt(frame: &mut Frame, mode: &Mode, unsent: &[Outgoing]) {
    let reversed = Style::new().add_modifier(Modifier::REVERSED);
    let dim = Style::new().fg(Color::DarkGray);
    let mut head: Vec<Line> = Vec::new();
    let mut items: Vec<Line> = Vec::new();
    let mut tail: Vec<Line> = Vec::new();
    let mut cursor = None;
    let mut prewrapped = false;
    let screen = frame.area();
    let max_height = screen.height.saturating_sub(2).max(3);
    let (title, hint) = match mode {
        Mode::Answer(form) => {
            let question = form.question();
            let entry = form.entry();
            let several = form.questions.len() > 1;
            if several {
                let tabs: Vec<Span> = (0..form.questions.len())
                    .map(|index| {
                        let mark = if form.answered[index] { "✓" } else { "" };
                        let tab = format!(" {}{mark} ", index + 1);
                        if index == form.current {
                            Span::styled(tab, reversed)
                        } else {
                            Span::raw(tab)
                        }
                    })
                    .collect();
                head.push(Line::from(tabs));
            }
            let typing = |text: &str, focused: bool| {
                format!("{}{}", clean(text), if focused { "▏" } else { "" })
            };
            if question.choices.is_empty() {
                head.push(Line::raw(typing(&entry.other, true)));
            } else {
                for (index, choice) in question.choices.iter().enumerate() {
                    let box_ = match (question.multi, entry.picked[index]) {
                        (false, _) => "",
                        (true, true) => "[x] ",
                        (true, false) => "[ ] ",
                    };
                    items.push(Line::raw(format!("{box_}{}", clean(choice))));
                }
                let other = form.focus == Focus::Other;
                items.push(Line::raw(if other || !entry.other.is_empty() {
                    format!("Other: {}", typing(&entry.other, other))
                } else {
                    "Other…".to_string()
                }));
                cursor = Some(entry.cursor);
                let note = form.focus == Focus::Note;
                tail.push(Line::styled(
                    format!("Note: {}", typing(&entry.note, note)),
                    if note { Style::new() } else { dim },
                ));
            }
            let arrows = if several { "  ←/→ question" } else { "" };
            let hint = match form.focus {
                _ if form.sending.is_some() => "sending…  esc close".to_string(),
                Focus::Choices if question.multi => {
                    format!("space pick  enter send  tab note{arrows}  esc cancel")
                }
                Focus::Choices => format!("enter send  tab note{arrows}  esc cancel"),
                Focus::Note => format!("enter send  tab choices{arrows}  esc back"),
                Focus::Other if question.choices.is_empty() => {
                    format!("enter send{arrows}  esc cancel")
                }
                Focus::Other => format!("enter send  tab note{arrows}  esc back"),
            };
            let title = if several {
                format!(
                    "{}/{} {}",
                    form.current + 1,
                    form.questions.len(),
                    clean(&question.prompt)
                )
            } else {
                clean(&question.prompt)
            };
            (title, hint)
        }
        Mode::Forward(forward) => {
            head.push(Line::raw(format!("to: {}▏", clean(&forward.query))));
            match &forward.agents {
                None => head.push(Line::styled("listing hc terminals…", dim)),
                Some(Err(err)) => head.push(Line::styled(clean(err), Style::new().fg(Color::Red))),
                Some(Ok(_)) => {
                    items.extend(forward.matches().into_iter().map(agent_line));
                    cursor = Some(forward.cursor);
                }
            }
            (
                "Forward".to_string(),
                "type to filter or bot:name, hc:t12  ctrl-j/ctrl-k move  enter forward  esc cancel"
                    .to_string(),
            )
        }
        Mode::Chat(chat) => {
            prewrapped = true;
            let width = usize::from(popup(screen, 1).width.saturating_sub(2));
            let to = if chat.recipients.is_empty() {
                "to: type @ to add a recipient".to_string()
            } else {
                let names: Vec<String> =
                    chat.recipients.iter().map(|r| clean(&mention(r))).collect();
                format!("to: {}", names.join(" "))
            };
            let mut below = Vec::new();
            let picking = chat.mention().is_some();
            if picking {
                match &chat.agents {
                    None => below.push(Line::styled("listing hc terminals…", dim)),
                    Some(Err(err)) => {
                        below.push(Line::styled(clean(err), Style::new().fg(Color::Red)))
                    }
                    Some(Ok(_)) => {
                        items.extend(chat.candidates().into_iter().map(agent_line));
                        if items.is_empty() {
                            below.push(Line::styled("no running agent matches", dim));
                        } else {
                            cursor = Some(chat.cursor);
                        }
                    }
                }
            }
            if let Some(oldest) = unsent.first() {
                below.push(Line::styled(
                    format!(
                        "{} unsent, oldest \"{}\": ctrl-r sends it again, ctrl-x drops it",
                        unsent.len(),
                        clean(&chat_title(&oldest.text))
                    ),
                    Style::new().fg(Color::Red),
                ));
            }
            // Rows inside the borders, less the hint, the picker's rows and the lines below the text.
            let picker = items.len().min(PICKER_ROWS);
            let free = usize::from(max_height).saturating_sub(3 + picker + below.len());
            let to = wrapped(&to, width, Style::new().fg(Color::Cyan));
            let to_rows = to.len().min(TO_ROWS).min(free.saturating_sub(1)).max(1);
            head.extend(to.into_iter().rev().take(to_rows).rev());
            let text = wrapped(&format!("{}▏", clean(&chat.text)), width, Style::new());
            let text_rows = free.saturating_sub(to_rows).max(1);
            head.extend(
                text.iter()
                    .skip(text.len().saturating_sub(text_rows))
                    .cloned(),
            );
            head.extend(below);
            let hint = if picking {
                "ctrl-j/k move  enter/tab add  or @bot:name, @hc:t12  esc close"
            } else {
                "enter send  backspace on empty text drops a recipient  esc close"
            }
            .to_string();
            ("Chat".to_string(), hint)
        }
        Mode::Normal | Mode::Help => return,
    };
    let fixed = (head.len() + tail.len()) as u16 + 3;
    let rows = usize::from(max_height.saturating_sub(fixed).max(1));
    let mut body = head;
    if !items.is_empty() {
        let shown = window(items.len(), cursor.unwrap_or(0), rows);
        for (index, line) in items.into_iter().enumerate() {
            if shown.contains(&index) {
                body.push(if Some(index) == cursor {
                    line.style(reversed)
                } else {
                    line
                });
            }
        }
    }
    body.extend(tail);
    body.push(Line::styled(hint, dim));
    let area = popup(screen, (body.len() as u16 + 2).min(max_height));
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {title} "));
    let paragraph = Paragraph::new(body).block(block);
    let paragraph = if cursor.is_none() && !prewrapped {
        paragraph.wrap(Wrap { trim: false })
    } else {
        paragraph
    };
    frame.render_widget(paragraph, area);
}
