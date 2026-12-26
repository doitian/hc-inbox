use std::ops::Range;

use hc_inbox_proto::{Address, AddressKind, Message, ReviewRequest, Status, json};
use jiff::tz::TimeZone;
use ratatui::Frame;
use ratatui::buffer::CellWidth;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap};

use crate::app::{
    App, Closing, ConfirmTarget, Confirmation, Connection, LinearChoice, Mode, Outgoing, Tab,
    current_question, is_linear_linked, mention, title as chat_title,
};
use crate::mouse::{DetailMouse, HitMap, ModalKind, ScrollTarget, Shortcut, Target};
use crate::pretty;
use crate::worker::Agent;

mod answer;

fn panel(title: impl Into<Line<'static>>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().dark_gray())
        .title(title.into().cyan().bold())
}

fn selection() -> Style {
    Style::new().cyan().bold().reversed()
}

fn divider(label: &str, width: usize, active: bool) -> Line<'static> {
    let style = if active {
        Style::new().cyan().bold()
    } else {
        Style::new().dark_gray()
    };
    let mut line = Line::from(Span::styled(format!("─ {label} "), style));
    if line.width() > width {
        return Line::raw("─".repeat(width)).dark_gray();
    }
    line.push_span(Span::raw("─".repeat(width - line.width())).dark_gray());
    line
}

#[derive(Clone, Copy)]
struct Hint {
    key: &'static str,
    label: &'static str,
    action: Option<Shortcut>,
}

const fn hint_item(key: &'static str, label: &'static str, action: Option<Shortcut>) -> Hint {
    Hint { key, label, action }
}

/// Leave out whole shortcuts when the terminal is narrow.
fn shortcuts(
    keys: &[Hint],
    width: u16,
    mut hit_origin: Option<(u16, u16, &mut HitMap)>,
) -> Line<'static> {
    let mut line = Line::default();
    let mut remaining = usize::from(width);
    let mut offset = 0usize;
    for hint in keys {
        let gap = if line.spans.is_empty() { "" } else { "  " };
        let key = Span::raw(hint.key).cyan().bold();
        let label = Span::raw(hint.label);
        let item_width = key.width() + 1 + label.width();
        let size = gap.len() + item_width;
        if size <= remaining {
            if !gap.is_empty() {
                line.push_span(gap);
                offset += gap.len();
            }
            line.push_span(key);
            line.push_span(" ");
            line.push_span(label);
            if let (Some(action), Some((origin_x, y, hits))) = (hint.action, hit_origin.as_mut()) {
                hits.click(
                    Rect::new(
                        origin_x.saturating_add(offset as u16),
                        *y,
                        item_width as u16,
                        1,
                    ),
                    Target::Shortcut(action),
                );
            }
            offset += item_width;
            remaining -= size;
        }
    }
    line
}

fn border_keys(keys: &[Hint], area: Rect, hits: &mut HitMap) -> Line<'static> {
    let width = area.width.saturating_sub(2);
    let hit_origin =
        (area.height >= 2).then_some((area.x.saturating_add(2), area.y + area.height - 1, hits));
    let mut line = shortcuts(keys, width.saturating_sub(2), hit_origin).fg(Color::Reset);
    line.spans.insert(0, Span::raw(" "));
    line.push_span(" ");
    line
}

const HELP: &[(&str, &str)] = &[
    ("j/k  ↑/↓", "previous / next message (also ctrl-k / ctrl-j)"),
    ("g/G", "first / last message"),
    ("space", "scroll down (also ctrl-f or PgDn)"),
    ("shift+space", "scroll up (also ctrl-b, b or PgUp)"),
    (
        "mouse",
        "click items, tabs and shortcuts; wheel moves or scrolls",
    ),
    ("drag", "select and copy text in the message pane"),
    (
        "tab / shift+tab",
        "switch Pending / Tracking / All (also a / A)",
    ),
    ("p", "raw payload / message body"),
    ("enter", "answer questions (←/→ switch, tab for a note)"),
    ("r", "review in plannotator-tui"),
    ("f", "forward to an hc agent or bot"),
    ("ctrl-y", "copy a prompt for an agent to check this message"),
    ("c", "chat with agents picked with @"),
    ("l", "triage in Linear / unlink from Linear"),
    ("v", "select messages for batch actions; v again cancels"),
    ("d", "mark done"),
    ("x", "dismiss"),
    ("y / n", "confirm / cancel closing or unlinking"),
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

const BOT: char = '\u{f085}'; // nf-fa-gears
const WEBHOOK: char = '\u{f062f}'; // nf-md-webhook

fn terminal_icon(terminal: Option<&Agent>) -> char {
    match terminal {
        Some(t) if t.bot.is_some() => BOT,
        Some(t) if t.is_agent() => '\u{f06a9}', // nf-md-robot
        _ => '\u{f120}',                        // nf-fa-terminal
    }
}

fn participant_icon(kind: AddressKind, terminal: Option<&Agent>) -> char {
    match kind {
        AddressKind::Hc => terminal_icon(terminal),
        AddressKind::Bot => BOT,
        AddressKind::Http => WEBHOOK,
        AddressKind::User => '\u{f007}', // nf-fa-user
    }
}

fn participant(
    out: &mut Vec<Line<'static>>,
    app: &App,
    address: &Address,
    prefix: &'static str,
    suffix: &str,
    width: usize,
) {
    let terminal = app.terminal(address);
    let icon = participant_icon(address.kind, terminal);
    let mut text = address.to_string();
    if let Some(name) = address.name.as_deref().filter(|s| !s.is_empty()) {
        text.push_str(" (");
        text.push_str(name);
        text.push(')');
    }
    let mut line = Line::from(vec![
        Span::raw(prefix).dark_gray(),
        Span::raw(format!("{icon} ")).cyan(),
        Span::raw(clean(&text)),
    ]);
    if !suffix.is_empty() {
        line.push_span(Span::raw(clean(suffix)).dark_gray());
    }
    out.push(line);

    let Some(terminal) = terminal else { return };
    let target = address
        .address
        .as_deref()
        .and_then(|a| a.rsplit('/').next());
    let parts = [
        app.terminal_label(terminal).filter(|s| Some(*s) != target),
        terminal.agent.as_deref(),
        terminal.place.as_deref(),
    ];
    text.clear();
    for (i, part) in parts.iter().copied().enumerate() {
        if let Some(value) = part
            && !value.is_empty()
            && part != address.name.as_deref()
            && !parts[..i].contains(&part)
        {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            text.push_str(value);
        }
    }
    if !text.is_empty() {
        terminal_lines(out, &clean(&text), width);
    }
}

fn terminal_lines(out: &mut Vec<Line<'static>>, mut text: &str, width: usize) {
    let indent = "       ";
    let indent = &indent[..indent.len().min(width.saturating_sub(2))];
    let columns = width.saturating_sub(indent.len()).max(2);
    while !text.is_empty() {
        let mut used = 0;
        let mut end = 0;
        for grapheme in Span::raw(text).styled_graphemes(Style::new()) {
            used += usize::from(grapheme.symbol.cell_width());
            if used > columns && end > 0 {
                break;
            }
            end += grapheme.symbol.len();
        }
        if end < text.len()
            && !text[end..].starts_with(' ')
            && let Some(space) = text[..end].rfind(' ').filter(|&i| i > 0)
        {
            end = space;
        }
        let (line, rest) = text.split_at(end);
        out.push(Line::raw(format!("{indent}{line}")).dark_gray());
        text = rest.trim_start();
    }
}

fn status_style(status: Status) -> Style {
    match status {
        Status::New => Style::new().fg(Color::Blue),
        Status::Triage => Style::new().fg(Color::Magenta),
        Status::Pending => Style::new().fg(Color::Yellow),
        Status::Done => Style::new().green(),
    }
}

pub fn render(frame: &mut Frame, app: &App) {
    let mut hits = HitMap::default();
    let active_normal = app.mode == Mode::Normal && app.confirmation.is_none();
    let [main, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
    let list_width = (u32::from(main.width) * 38 + 50) / 100;
    let [list, detail] = Layout::horizontal([
        Constraint::Length(list_width.min(48) as u16),
        Constraint::Min(0),
    ])
    .areas(main);
    let selected = app.selected();
    render_list(frame, app, list, active_normal.then_some(&mut hits));
    render_detail(
        frame,
        app,
        selected,
        detail,
        active_normal.then_some(&mut hits),
    );
    if app.mode != Mode::Normal || app.confirmation.is_some() {
        frame
            .buffer_mut()
            .set_style(main, Style::new().dim().not_reversed());
    }
    if let Some(pending) = &app.confirmation {
        render_confirmation(frame, app, pending, &mut hits);
        *app.mouse.borrow_mut() = hits;
        return;
    }
    render_footer(
        frame,
        app,
        selected,
        footer,
        active_normal.then_some(&mut hits),
    );
    match &app.mode {
        Mode::Normal => {}
        Mode::Help => render_help(frame, &mut hits),
        mode => render_prompt(frame, app, mode, &app.unsent, &mut hits),
    }
    *app.mouse.borrow_mut() = hits;
}

fn list_tabs(app: &App, area: Rect, hits: Option<&mut HitMap>) -> Line<'static> {
    let border_width = usize::from(area.width.saturating_sub(2));
    let counts = Tab::ALL.map(|tab| app.tab_count(tab));
    let build = |names: [&str; 3], spaced: bool| -> Vec<(Tab, Span<'static>)> {
        Tab::ALL
            .into_iter()
            .enumerate()
            .map(|(i, tab)| {
                let text = if spaced {
                    format!(" {} ({}) ", names[i], counts[i])
                } else {
                    format!(" {}({}) ", names[i], counts[i])
                };
                let style = if tab == app.tab {
                    selection()
                } else if counts[i] > 0 {
                    Style::new().fg(Color::Reset)
                } else {
                    Style::new().dark_gray()
                };
                (tab, Span::styled(text, style))
            })
            .collect()
    };
    let candidates = [
        build(["Pending", "Tracking", "All"], true),
        build(["Pending", "Tracking", "All"], false),
        build(["Pending", "Track", "All"], false),
    ];
    let tabs = candidates
        .into_iter()
        .find(|tabs| tabs.iter().map(|(_, s)| s.width()).sum::<usize>() <= border_width)
        .unwrap_or_else(|| {
            vec![(
                app.tab,
                Span::styled(
                    format!(" {} ({}) ", app.tab.label(), app.tab_count(app.tab)),
                    selection(),
                ),
            )]
        });
    if let Some(hits) = hits
        && area.width >= 2
        && area.height >= 1
    {
        let mut x = area.x + 1;
        let max_x = area.x + area.width - 1;
        for (tab, span) in &tabs {
            let w = (span.width() as u16).min(max_x.saturating_sub(x));
            if w > 0 {
                hits.click(Rect::new(x, area.y, w, 1), Target::SelectTab(*tab));
                x = x.saturating_add(w);
            }
        }
    }
    Line::from_iter(tabs.into_iter().map(|(_, span)| span))
}

fn render_list(frame: &mut Frame, app: &App, area: Rect, mut hits: Option<&mut HitMap>) {
    let visible = app.visible();
    let selected_range = app.selected_range();
    let tabs = list_tabs(app, area, hits.as_deref_mut());
    let cursor_pos = app.selected_position();
    let items: Vec<ListItem> = visible
        .iter()
        .enumerate()
        .map(|(idx, message)| {
            let mut spans = Vec::new();
            let in_batch = selected_range
                .as_ref()
                .is_some_and(|range| range.contains(&idx));
            if selected_range.is_some() {
                if in_batch {
                    spans.push(Span::raw("● ").cyan().bold());
                } else {
                    spans.push(Span::raw("  "));
                }
            }
            if app.tab == Tab::All {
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
            if open > 0 {
                spans.push(Span::raw(format!("?{open} ")).yellow().bold());
            }
            if message.review.is_some() {
                spans.push(Span::raw("\u{f0f6} ").magenta());
            }
            if let Some(linear) = message.linear.as_ref().filter(|l| l.linked) {
                spans.push(
                    Span::raw(format!("\u{f08e} {} ", clean(&linear.identifier)))
                        .blue()
                        .bold(),
                );
            }
            spans.push(Span::raw(title_line(&message.title)));
            let item = ListItem::new(Line::from(spans));
            if in_batch && cursor_pos != Some(idx) {
                item.style(Style::new().cyan().bold())
            } else {
                item
            }
        })
        .collect();
    let mut state = ListState::default().with_selected(app.selected_position());
    let empty = items.is_empty();
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().dark_gray())
        .title(tabs);
    let inner = block.inner(area);
    if let Some(range) = &selected_range {
        let count = range.end() - range.start() + 1;
        block = block.title_bottom(Line::from(format!(" {count} selected ")).cyan().bold());
    }
    if let Some(index) = state.selected()
        && visible.len() > usize::from(inner.height)
    {
        block = block
            .title_bottom(Line::from(format!(" {}/{} ", index + 1, visible.len())).right_aligned());
    }
    let list = List::new(items)
        .block(block)
        .highlight_symbol("▌ ")
        .highlight_style(selection());
    frame.render_stateful_widget(list, area, &mut state);
    if let Some(hits) = hits {
        hits.scroll(area, ScrollTarget::MessageList);
        let offset = state.offset();
        for row in 0..usize::from(inner.height) {
            let index = offset + row;
            if index >= visible.len() {
                break;
            }
            hits.click(
                Rect::new(inner.x, inner.y + row as u16, inner.width, 1),
                Target::SelectMessage(index),
            );
        }
    }
    if empty {
        let inner = area.inner(ratatui::layout::Margin::new(2, 1));
        let text = match (&app.connection, app.tab) {
            (Connection::Connecting, _) => "Connecting…",
            (Connection::Lost(_), _) => "Not connected",
            (Connection::Live, Tab::Pending) => "Nothing pending",
            (Connection::Live, Tab::Tracking) => "Nothing tracked in Linear",
            (Connection::Live, Tab::All) => "No messages",
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::new().fg(Color::DarkGray)),
            inner,
        );
    }
}

struct DetailLines {
    lines: Vec<Line<'static>>,
    review: Option<Range<usize>>,
    linear: Option<Range<usize>>,
    questions: Vec<Range<usize>>,
}

/// With `indent`, JSON bodies and payloads show indented; without, as written (a payload
/// compact), which wraps to fewer rows.
fn detail_lines(app: &App, message: &Message, width: usize, indent: bool) -> DetailLines {
    let dim = Style::new().fg(Color::DarkGray);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut out: Vec<Line> = title_lines(&message.title)
        .map(|line| Line::styled(clean(line), bold))
        .collect();
    let mut review_range = None;
    let mut linear_range = None;
    let mut question_ranges = Vec::with_capacity(message.questions.len());
    let mut state = vec![Span::styled(
        message.status.as_str(),
        status_style(message.status).bold(),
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
        format!("  {updated}  v{}", message.version),
        dim,
    ));
    out.push(Line::from(state));
    let source = &message.source;
    if let Some(sender) = &message.sender {
        let via = format!(" via {source}");
        participant(&mut out, app, sender, "from ", &via, width);
    } else if source.starts_with("feed:") {
        out.push(Line::from(vec![
            Span::styled("from ", dim),
            Span::raw(format!("{WEBHOOK} ")).cyan(),
            Span::raw(clean(source)),
        ]));
    } else {
        out.push(Line::styled(
            clean(&format!("from unknown via {source}")),
            dim,
        ));
    }
    for (i, subscriber) in message.subscribers.iter().enumerate() {
        let prefix = if i == 0 { "to   " } else { "     " };
        participant(&mut out, app, subscriber, prefix, "", width);
    }
    if !message.labels.is_empty() {
        let labels: Vec<String> = message.labels.iter().map(|l| clean(l)).collect();
        out.push(Line::raw(format!("\u{f02c} {}", labels.join(" · "))).magenta());
    }
    if let Some(linear) = &message.linear {
        let start = out.len();
        let state = if linear.linked { "tracked" } else { "unlinked" };
        let mut spans = vec![
            Span::raw(format!(
                "\u{f08e} Linear {} ({state})  ",
                clean(&linear.identifier)
            ))
            .blue()
            .bold(),
            Span::styled(
                clean(&linear.url),
                Style::new()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED),
            ),
        ];
        if linear.linked {
            spans.push(Span::raw("  "));
            spans.push(Span::raw("l ").cyan().bold());
            spans.push(Span::raw("unlink"));
            linear_range = Some(start..start + 1);
        } else if message.status != Status::Done {
            spans.push(Span::raw("  "));
            spans.push(Span::raw("l ").cyan().bold());
            spans.push(Span::raw("track again"));
            linear_range = Some(start..start + 1);
        }
        out.push(Line::from(spans));
    }
    if let Some(review) = &message.review {
        let start = out.len();
        out.push(Line::from(vec![
            Span::raw(format!("\u{f0f6} {}  ", describe_review(review))).magenta(),
            Span::raw("r ").cyan().bold(),
            Span::raw("review"),
        ]));
        review_range = Some(start..out.len());
    }
    if let Some(url) = &message.url {
        out.push(Line::styled(
            clean(url),
            Style::new()
                .fg(Color::Cyan)
                .add_modifier(Modifier::UNDERLINED),
        ));
    }
    if app.shows_payload(&message.id) {
        match &message.payload {
            Some(payload) => {
                out.push(divider("Payload", width, true));
                if indent {
                    out.extend(lines(&pretty::payload(payload.get())));
                } else {
                    out.extend(lines(&json::compact(payload.get())));
                }
            }
            None => out.push(Line::styled("no payload (p shows the body)", dim)),
        }
    } else if !message.body.trim().is_empty() {
        out.push(divider("Body", width, false));
        match indent.then(|| pretty::json_text(&message.body)).flatten() {
            Some(json) => out.extend(lines(&json)),
            None => out.extend(lines(&message.body)),
        }
    }
    let current = current_question(message);
    for (index, question) in message.questions.iter().enumerate() {
        if index == 0 {
            out.push(divider("Questions", width, false));
        } else {
            out.push(Line::raw(""));
        }
        let question_start = out.len();
        let answer = message.answers.iter().find(|a| a.question == question.id);
        let marker = if answer.is_some() {
            Span::raw("✓ ").green()
        } else if current.is_some_and(|q| q.id == question.id) && message.status != Status::Done {
            Span::raw("▶ ").yellow()
        } else {
            Span::raw("○ ").dark_gray()
        };
        out.push(Line::from(vec![
            marker,
            Span::raw(format!(
                "{}: {}",
                clean(&question.id),
                clean(&question.prompt)
            ))
            .bold(),
        ]));
        if let Some(context) = &question.context {
            out.extend(lines(context).map(|line| line.style(dim)));
        }
        for (index, choice) in question.choices.iter().enumerate() {
            let recommended = question.recommended.as_ref() == Some(choice);
            let mut line = Line::raw(format!("    {}. {}", index + 1, clean(choice)));
            if recommended {
                line.push_span(Span::raw("  (recommended)").cyan());
            }
            out.push(line);
        }
        if let Some(answer) = answer {
            let mut parts: Vec<String> = answer.selected.iter().map(|s| clean(s)).collect();
            if let Some(other) = &answer.other {
                parts.push(clean(other));
            }
            out.push(Line::from(format!("    answered: {}", parts.join(", "))).green());
            if let Some(note) = &answer.note {
                out.push(Line::from(vec![
                    Span::raw("    Note: ").cyan(),
                    Span::raw(clean(note)),
                ]));
            }
        }
        question_ranges.push(question_start..out.len());
    }
    DetailLines {
        lines: out,
        review: review_range,
        linear: linear_range,
        questions: question_ranges,
    }
}

fn describe_review(review: &ReviewRequest) -> String {
    match review {
        ReviewRequest::File { path, .. } => format!("file {}", clean(path)),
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
                .as_deref()
                .or(terminal.as_deref())
                .map(|where_| format!(" of {}", clean(where_)))
                .unwrap_or_default();
            format!("diff{of} ({scope})")
        }
    }
}

fn render_detail(
    frame: &mut Frame,
    app: &App,
    selected: Option<&Message>,
    area: Rect,
    hits: Option<&mut HitMap>,
) {
    let title = " \u{f0e0} Message ";
    let mut block = panel(title);
    let Some(message) = selected else {
        app.detail_max.set(0);
        frame.render_widget(block, area);
        return;
    };
    let inner = block.inner(area);
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let id = Line::raw(format!(" {} ", clean(&message.id))).dark_gray();
    let id_fits = id.width() <= width;
    let content = |indent| {
        let mut detail = detail_lines(app, message, width, indent);
        if !id_fits {
            detail.lines.push(id.clone());
        }
        let paragraph = Paragraph::new(detail.lines.clone()).wrap(Wrap { trim: false });
        let rows = paragraph.line_count(inner.width);
        (paragraph, rows, detail)
    };
    let (mut paragraph, mut rows, mut detail) = content(true);
    if rows > usize::from(u16::MAX) {
        (paragraph, rows, detail) = content(false);
    }
    if id_fits {
        block = block.title_bottom(id.right_aligned());
    }
    let max = rows.saturating_sub(height).min(usize::from(u16::MAX)) as u16;
    app.detail_max.set(max);
    let top = app.detail_scroll.get().min(max);
    app.detail_scroll.set(top);
    app.detail_page.set(inner.height.clamp(1, 10));
    let mut text_area = Rect::default();
    if let Some(hits) = hits {
        hits.scroll(area, ScrollTarget::Detail);
        let visible_rows = (rows - usize::from(top)).min(height) as u16;
        text_area = Rect::new(inner.x, inner.y, inner.width, visible_rows);
        hits.detail = text_area;
        if (detail.review.is_some() || detail.linear.is_some() || !detail.questions.is_empty())
            && inner.width > 0
            && inner.height > 0
        {
            let mut offsets = Vec::with_capacity(detail.lines.len() + 1);
            offsets.push(0);
            let mut total = 0;
            for line in &detail.lines {
                total += Paragraph::new(vec![line.clone()])
                    .wrap(Wrap { trim: false })
                    .line_count(inner.width)
                    .max(1);
                offsets.push(total);
            }
            debug_assert_eq!(total, rows);
            let vis_start = usize::from(top);
            let vis_end = vis_start + height;
            let span_rect = |range: Range<usize>| -> Option<Rect> {
                let row_start = offsets[range.start].max(vis_start);
                let row_end = offsets[range.end].min(vis_end);
                (row_start < row_end).then(|| {
                    Rect::new(
                        inner.x,
                        inner.y + (row_start - vis_start) as u16,
                        inner.width,
                        (row_end - row_start) as u16,
                    )
                })
            };
            if let Some(range) = detail.review
                && let Some(rect) = span_rect(range)
            {
                hits.click(rect, Target::Review);
            }
            if let Some(range) = detail.linear
                && let Some(rect) = span_rect(range)
            {
                hits.click(rect, Target::Linear);
            }
            for (index, range) in detail.questions.into_iter().enumerate() {
                if let Some(rect) = span_rect(range) {
                    hits.click(rect, Target::OpenQuestion(index));
                }
            }
        }
    }
    if max > 0 {
        let start = usize::from(top) + 1;
        let end = usize::from(top) + height;
        let mut position = Line::raw(format!(" {start}–{end}/{rows} "));
        let available = width.saturating_sub(Line::raw(title).width() + 1);
        if position.width() <= available {
            if position.width() + 18 <= available {
                position.push_span("space/shift+space ");
            } else if position.width() + 8 <= available {
                position.push_span("space/b ");
            }
            block = block.title_top(position.right_aligned().cyan());
        }
    }
    frame.render_widget(paragraph.block(block).scroll((top, 0)), area);
    if let Some(DetailMouse::Drag(drag)) = app.detail_mouse {
        drag.paint(frame.buffer_mut(), text_area, selection());
    }
}

fn render_footer(
    frame: &mut Frame,
    app: &App,
    selected: Option<&Message>,
    area: Rect,
    hits: Option<&mut HitMap>,
) {
    let (text, style) = match (&app.notice, &app.connection) {
        (Some(notice), _) => {
            if let Some(hits) = hits {
                hits.click(area, Target::ClearNotice);
            }
            (
                format!(
                    "{} {}",
                    if notice.error { "\u{f071}" } else { "\u{f05a}" },
                    clean(&notice.text)
                ),
                if notice.error {
                    Style::new().fg(Color::Red)
                } else {
                    Style::new().fg(Color::Green)
                },
            )
        }
        (None, Connection::Lost(reason)) => (
            format!("\u{f071} Not connected: {}; retrying", clean(reason)),
            Style::new().fg(Color::Red),
        ),
        (None, _) if app.mode == Mode::Help => ("Press any key to close".into(), Style::new()),
        (None, _) if app.mode != Mode::Normal => return,
        (None, _) => {
            let mut keys = Vec::with_capacity(14);
            if app.is_selecting() {
                let batch = app.batch_selected();
                let any_open = batch.iter().any(|m| m.status != Status::Done);
                let any_unlinked = batch
                    .iter()
                    .any(|m| m.status != Status::Done && !is_linear_linked(m));
                keys.push(hint_item("v", "cancel", Some(Shortcut::ToggleSelect)));
                keys.push(hint_item("j/k", "select", None));
                if any_open {
                    keys.extend([
                        hint_item("d", "done", Some(Shortcut::Done)),
                        hint_item("x", "dismiss", Some(Shortcut::Dismiss)),
                        hint_item(
                            "l",
                            if any_unlinked { "linear" } else { "unlink" },
                            Some(Shortcut::Linear),
                        ),
                    ]);
                }
                if !batch.is_empty() {
                    keys.push(hint_item("f", "forward", Some(Shortcut::Forward)));
                    keys.push(hint_item(
                        "ctrl-y",
                        "copy prompt",
                        Some(Shortcut::CopyPrompt),
                    ));
                }
                keys.push(hint_item("q", "quit", Some(Shortcut::Quit)));
                let hit_origin = hits.map(|h| (area.x, area.y, h));
                frame.render_widget(shortcuts(&keys, area.width, hit_origin), area);
                return;
            }
            let open = selected.filter(|m| m.status != Status::Done);
            let linked = selected.is_some_and(is_linear_linked);
            if linked {
                keys.push(hint_item("l", "unlink", Some(Shortcut::Linear)));
            }
            if open.is_some_and(|m| !m.questions.is_empty()) {
                keys.push(hint_item("enter", "answer", Some(Shortcut::Answer)));
            }
            keys.push(hint_item("?", "help", Some(Shortcut::Help)));
            if let Some(message) = selected {
                keys.push(hint_item("j/k", "move", None));
                if message.review.is_some()
                    || !message.body.trim().is_empty()
                    || message.payload.is_some()
                {
                    keys.push(hint_item("r", "review", Some(Shortcut::Review)));
                }
                keys.push(hint_item("f", "forward", Some(Shortcut::Forward)));
                keys.push(hint_item(
                    "ctrl-y",
                    "copy prompt",
                    Some(Shortcut::CopyPrompt),
                ));
            }
            keys.push(hint_item("c", "chat", Some(Shortcut::Chat)));
            if open.is_some() {
                keys.extend([
                    hint_item("d", "done", Some(Shortcut::Done)),
                    hint_item("x", "dismiss", Some(Shortcut::Dismiss)),
                ]);
            }
            if let Some(message) = selected {
                if app.shows_payload(&message.id) {
                    keys.push(hint_item("p", "body", Some(Shortcut::TogglePayload)));
                } else if message.payload.is_some() {
                    keys.push(hint_item("p", "payload", Some(Shortcut::TogglePayload)));
                }
            }
            keys.push(hint_item("tab", "switch", Some(Shortcut::NextTab)));
            if open.is_some()
                && !linked
                && (app.linear_configured || selected.is_some_and(|m| m.linear.is_some()))
            {
                keys.push(hint_item("l", "linear", Some(Shortcut::Linear)));
            }
            if app.visible().len() > 1 {
                keys.push(hint_item("v", "select", Some(Shortcut::ToggleSelect)));
            }
            keys.push(hint_item("q", "quit", Some(Shortcut::Quit)));
            let hit_origin = hits.map(|h| (area.x, area.y, h));
            frame.render_widget(shortcuts(&keys, area.width, hit_origin), area);
            return;
        }
    };
    frame.render_widget(Paragraph::new(text).style(style), area);
}

fn popup(area: Rect, height: u16) -> Rect {
    let width = area.width.saturating_sub(8).clamp(20, 90).min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + area.height.saturating_sub(height.saturating_add(2)),
        width,
        height,
    }
}

fn render_confirmation(frame: &mut Frame, app: &App, pending: &Confirmation, hits: &mut HitMap) {
    let screen = frame.area();
    let width = popup(screen, 1).width.saturating_sub(2);
    let lines = match &pending.target {
        ConfirmTarget::Single { id, version } => {
            let Some(message) = app.message(id).filter(|m| m.version == *version) else {
                let area = popup(screen, 3);
                hits.click(screen, Target::CloseConfirmation);
                frame.render_widget(Clear, area);
                frame.render_widget(
                    Paragraph::new("Message changed. Esc to go back.").block(panel(" Cancelled ")),
                    area,
                );
                return;
            };
            if matches!(pending.action, Closing::UnlinkLinear) {
                let key = message
                    .linear
                    .as_ref()
                    .map(|l| clean(&l.identifier))
                    .unwrap_or_else(|| "issue".to_string());
                vec![
                    Line::raw(format!("Unlink {key} from Linear?"))
                        .yellow()
                        .bold(),
                    Line::raw(title_line(&message.title)),
                    Line::raw(
                        "Unlinking stops watching the Linear issue and sets its status to Canceled.",
                    ),
                ]
            } else {
                let (action, warning) = match &pending.action {
                    Closing::Done => (
                        "Mark done?".to_owned(),
                        if message.answers.is_empty() {
                            "This closes the message without sending any answers."
                        } else {
                            "Only saved answers will be included."
                        },
                    ),
                    Closing::Dismiss => (
                        "Dismiss?".into(),
                        "Dismissal sends no answers, even those already saved.",
                    ),
                    Closing::Review => (
                        "Start review?".into(),
                        "The review can close this message without sending your answers.",
                    ),
                    Closing::Partial(answers) => (
                        "Finish with unanswered questions?".into(),
                        if answers.is_empty() {
                            "This closes the message without sending any answers."
                        } else {
                            "Only the answers you've given will be included."
                        },
                    ),
                    Closing::UnlinkLinear => unreachable!("handled above"),
                };
                let unsaved = message
                    .questions
                    .iter()
                    .filter(|q| {
                        !message.answers.iter().any(|a| a.question == q.id)
                            && !matches!(&pending.action, Closing::Partial(answers) if answers.iter().any(|a| a.question == q.id))
                    })
                    .count();
                let mut lines = vec![
                    Line::raw(action).yellow().bold(),
                    Line::raw(title_line(&message.title)),
                ];
                if unsaved > 0 {
                    lines.push(
                        Line::raw(format!(
                            "{unsaved} of {} unanswered",
                            message.questions.len()
                        ))
                        .yellow(),
                    );
                }
                lines.push(Line::raw(warning));
                lines.push(Line::raw("You can't answer after the message is done.").bold());
                lines
            }
        }
        ConfirmTarget::Batch(targets) => {
            let mut messages = Vec::with_capacity(targets.len());
            for (id, version) in targets {
                let Some(message) = app.message(id).filter(|m| m.version == *version) else {
                    let area = popup(screen, 3);
                    hits.click(screen, Target::CloseConfirmation);
                    frame.render_widget(Clear, area);
                    frame.render_widget(
                        Paragraph::new("Messages changed. Esc to go back.")
                            .block(panel(" Cancelled ")),
                        area,
                    );
                    return;
                };
                messages.push(message);
            }
            let count = messages.len();
            match &pending.action {
                Closing::UnlinkLinear => {
                    let heading = if count == 1 {
                        let key = messages[0]
                            .linear
                            .as_ref()
                            .map(|l| clean(&l.identifier))
                            .unwrap_or_else(|| "issue".to_string());
                        format!("Unlink {key} from Linear?")
                    } else {
                        format!("Unlink {count} messages from Linear?")
                    };
                    vec![
                        Line::raw(heading).yellow().bold(),
                        Line::raw(
                            "Unlinking stops watching the Linear issues and sets their status to Canceled.",
                        ),
                    ]
                }
                Closing::Done | Closing::Dismiss => {
                    let with_questions =
                        messages.iter().filter(|m| !m.questions.is_empty()).count();
                    let heading = match (&pending.action, count) {
                        (Closing::Done, 1) => "Mark done?".to_string(),
                        (Closing::Done, n) => format!("Mark {n} messages done?"),
                        (_, 1) => "Dismiss?".to_string(),
                        (_, n) => format!("Dismiss {n} messages?"),
                    };
                    let warning = if matches!(pending.action, Closing::Done) {
                        "Open questions on these messages will close without new answers."
                    } else {
                        "Dismissal sends no answers, even those already saved."
                    };
                    vec![
                        Line::raw(heading).yellow().bold(),
                        Line::raw(format!("{with_questions} of {count} have questions")).yellow(),
                        Line::raw(warning),
                        Line::raw("You can't answer after messages are done.").bold(),
                    ]
                }
                Closing::Review | Closing::Partial(_) => unreachable!("not batch closings"),
            }
        }
    };
    let inset = u16::from(width >= 40);
    let body = Paragraph::new(lines).wrap(Wrap { trim: true });
    let rows = body.line_count(width - 2 * inset);
    let area = popup(screen, (rows + 2).min(usize::from(screen.height)) as u16);
    hits.modal = Some((area, ModalKind::Confirmation));
    let block = panel(" \u{f071} Confirm ")
        .border_style(Style::new().yellow())
        .title_bottom(border_keys(
            &[
                hint_item("y", "confirm", Some(Shortcut::ConfirmYes)),
                hint_item("n/esc", "cancel", Some(Shortcut::ConfirmCancel)),
            ],
            area,
            hits,
        ))
        .padding(ratatui::widgets::Padding::horizontal(inset));
    frame.render_widget(Clear, area);
    frame.render_widget(body.block(block), area);
}

fn render_help(frame: &mut Frame, hits: &mut HitMap) {
    hits.click(frame.area(), Target::CloseHelp);
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(key, what)| {
            Line::from(vec![
                Span::raw(format!("{key:>12}  ")).cyan().bold(),
                Span::raw(*what),
            ])
        })
        .collect();
    let area = popup(frame.area(), lines.len() as u16 + 2);
    frame.render_widget(Clear, area);
    let block = panel(" \u{f11c} Keys ").border_style(Style::new().cyan());
    frame.render_widget(Paragraph::new(lines).block(block), area);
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
    for grapheme in Span::raw(text).styled_graphemes(style) {
        let columns = usize::from(grapheme.symbol.cell_width());
        if used > 0 && used + columns > width {
            lines.push(Line::styled(std::mem::take(&mut line), style));
            used = 0;
        }
        line.push_str(grapheme.symbol);
        used += columns;
    }
    lines.push(Line::styled(line, style));
    lines
}

/// A candidate to forward or send to: a bot by its name, any other agent by its terminal.
fn agent_line(agent: &Agent) -> Line<'static> {
    let icon = terminal_icon(Some(agent));
    let mut line = Line::from(vec![
        Span::raw(format!("{icon} ")).cyan(),
        match &agent.bot {
            Some(bot) => Span::raw(format!("@{}  bot", clean(bot))).bold(),
            None => Span::raw(clean(&agent.address)).bold(),
        },
    ]);
    let address = agent.bot.as_ref().map(|_| &agent.address);
    for part in [&agent.name, &agent.agent, &agent.place]
        .into_iter()
        .flatten()
        .chain(address)
    {
        line.push_span("  ");
        line.push_span(clean(part));
    }
    line
}

/// The rows of a list shown in `rows` lines: a window that always holds `cursor`.
pub fn window(len: usize, cursor: usize, rows: usize) -> std::ops::Range<usize> {
    let rows = rows.max(1).min(len);
    let start = (cursor + 1).saturating_sub(rows).min(len - rows);
    start..start + rows
}

const FORWARD_PICK_HINTS: &[Hint] = &[
    hint_item("enter", "choose", Some(Shortcut::Submit)),
    hint_item("esc", "cancel", Some(Shortcut::Escape)),
    hint_item("ctrl-j/k", "move", None),
];

const FORWARD_SEND_HINTS: &[Hint] = &[
    hint_item("enter", "forward", Some(Shortcut::Submit)),
    hint_item("esc", "back", Some(Shortcut::Escape)),
];

const LINEAR_PICK_HINTS: &[Hint] = &[
    hint_item("enter", "track", Some(Shortcut::Submit)),
    hint_item("esc", "cancel", Some(Shortcut::Escape)),
    hint_item("ctrl-j/k", "move", None),
];

const CHAT_PICK_HINTS: &[Hint] = &[
    hint_item("enter/tab", "add", Some(Shortcut::ChatPick)),
    hint_item("esc", "close", Some(Shortcut::Escape)),
    hint_item("ctrl-j/k", "move", None),
    hint_item("@", "bot:name or hc:t12", None),
];

const CHAT_SEND_HINTS: &[Hint] = &[
    hint_item("enter", "send", Some(Shortcut::Submit)),
    hint_item("esc", "close", Some(Shortcut::Escape)),
    hint_item("backspace", "on empty text drops a recipient", None),
];

fn render_prompt(
    frame: &mut Frame,
    app: &App,
    mode: &Mode,
    unsent: &[Outgoing],
    hits: &mut HitMap,
) {
    let dim = Style::new().fg(Color::DarkGray);
    let mut head: Vec<Line> = Vec::new();
    let mut items: Vec<&Agent> = Vec::new();
    let mut linear_choices: Vec<LinearChoice> = Vec::new();
    let mut cursor = None;
    let screen = frame.area();
    let max_height = screen.height.saturating_sub(2).max(3);
    let columns = popup(screen, 1).width.saturating_sub(2);
    let inset = u16::from(columns >= 40);
    let width = usize::from(columns - 2 * inset);
    let mut picking_candidates = false;
    let (title, hint_items): (String, &'static [Hint]) = match mode {
        Mode::Answer(form) => return answer::render(frame, form, hits),
        Mode::Forward(crate::app::Forward {
            recipient: Some(to),
            note,
            ..
        }) => {
            let address = Line::raw(format!("Forward to {}", clean(&to.to_string()))).cyan();
            head.push(if address.width() > width {
                address.right_aligned()
            } else {
                address
            });
            let note = wrapped(
                &format!("Note (optional): {}▏", clean(note)),
                width,
                Style::new(),
            );
            let rows = usize::from(max_height.saturating_sub(3)).max(1);
            let start = note.len().saturating_sub(rows);
            head.extend(note.into_iter().skip(start));
            ("\u{f064} Forward".into(), FORWARD_SEND_HINTS)
        }
        Mode::Forward(forward) => {
            let mut query = Line::from(vec![
                Span::raw("to: ").cyan(),
                Span::raw(clean(&forward.query)),
                Span::raw("▏").cyan(),
            ]);
            if forward.query.is_empty() {
                query.push_span(Span::raw(" filter or type hc:t12, bot:name").dark_gray());
            } else if query.width() > width {
                query = query.right_aligned();
            }
            head.push(query);
            match &forward.agents {
                None => head.push(Line::styled("listing hc terminals…", dim)),
                Some(Err(err)) => head.push(Line::styled(clean(err), Style::new().fg(Color::Red))),
                Some(Ok(_)) => {
                    if !forward.query.contains(':') {
                        items = forward.matches();
                    }
                    if !items.is_empty() {
                        cursor = Some(forward.cursor);
                    } else if let Some(target) = forward.target() {
                        head.push(
                            Line::raw(format!("Direct to {}", clean(&target.to_string()))).yellow(),
                        );
                    } else if !forward.query.trim().is_empty() {
                        head.push(Line::raw("Invalid address").red());
                    } else {
                        head.push(Line::styled("No live terminals", dim));
                    }
                }
            }
            ("\u{f064} Forward".into(), FORWARD_PICK_HINTS)
        }
        Mode::Linear(linear) => {
            let mut query = Line::from(vec![
                Span::raw("project: ").cyan(),
                Span::raw(clean(&linear.query)),
                Span::raw("▏").cyan(),
            ]);
            if linear.query.is_empty() {
                query.push_span(Span::raw(" optional; filter or type project").dark_gray());
            } else if query.width() > width {
                query = query.right_aligned();
            }
            head.push(query);
            linear_choices = linear.choices(&app.linear_projects);
            if !linear_choices.is_empty() {
                cursor = Some(linear.cursor);
            } else {
                head.push(
                    Line::raw(format!("Use project \"{}\"", clean(linear.query.trim()))).yellow(),
                );
            }
            let title = if linear.targets.len() == 1 {
                "\u{f08e} Track in Linear".into()
            } else {
                format!("\u{f08e} Track {} in Linear", linear.targets.len())
            };
            (title, LINEAR_PICK_HINTS)
        }
        Mode::Chat(chat) => {
            let to = if chat.recipients.is_empty() {
                "to: type @ to add a recipient".to_string()
            } else {
                let agents = chat.agents.as_ref().and_then(|r| r.as_ref().ok());
                let mut to = String::from("to:");
                for recipient in &chat.recipients {
                    let terminal = agents
                        .filter(|_| recipient.kind == AddressKind::Hc)
                        .and_then(|agents| {
                            agents
                                .iter()
                                .find(|t| recipient.address.as_ref() == Some(&t.address))
                        });
                    to.push(' ');
                    to.push(participant_icon(recipient.kind, terminal));
                    to.push(' ');
                    to.push_str(&mention(recipient));
                }
                clean(&to)
            };
            let mut below = Vec::new();
            let picking = chat.mention().is_some();
            picking_candidates = picking;
            if picking {
                match &chat.agents {
                    None => below.push(Line::styled("listing hc terminals…", dim)),
                    Some(Err(err)) => {
                        below.push(Line::styled(clean(err), Style::new().fg(Color::Red)))
                    }
                    Some(Ok(_)) => {
                        items = chat.candidates();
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
            let picker = items.len().min(PICKER_ROWS);
            let free = usize::from(max_height).saturating_sub(2 + picker + below.len());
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
            let hints = if picking {
                CHAT_PICK_HINTS
            } else {
                CHAT_SEND_HINTS
            };
            ("\u{f086} Chat".into(), hints)
        }
        Mode::Normal | Mode::Help => return,
    };
    let rows = usize::from(max_height)
        .saturating_sub(head.len() + 2)
        .max(1);
    let mut item_rows = Vec::new();
    let mut top_count = None;
    if let Some(cursor) = cursor {
        if !linear_choices.is_empty() {
            let shown = window(linear_choices.len(), cursor, rows);
            if shown.len() < linear_choices.len() {
                top_count = Some((cursor + 1, linear_choices.len()));
            }
            for (index, choice) in linear_choices
                .into_iter()
                .enumerate()
                .skip(shown.start)
                .take(shown.len())
            {
                let row = head.len();
                let line = match choice {
                    LinearChoice::None => Line::styled("(No project)", Style::new().italic()),
                    LinearChoice::Project(name) => Line::from(vec![
                        Span::raw("\u{f07b} ").cyan(),
                        Span::raw(clean(name)).bold(),
                    ]),
                };
                head.push(if index == cursor {
                    line.style(selection())
                } else {
                    line
                });
                item_rows.push((row, index));
            }
        } else {
            let shown = window(items.len(), cursor, rows);
            if shown.len() < items.len() {
                top_count = Some((cursor + 1, items.len()));
            }
            for (index, agent) in items
                .into_iter()
                .enumerate()
                .skip(shown.start)
                .take(shown.len())
            {
                let row = head.len();
                let line = agent_line(agent);
                head.push(if index == cursor {
                    line.style(selection())
                } else {
                    line
                });
                item_rows.push((row, index));
            }
        }
    }
    let area = popup(screen, (head.len() as u16 + 2).min(max_height));
    hits.modal = Some((area, ModalKind::Popup));
    match mode {
        Mode::Forward(forward) if forward.recipient.is_none() => {
            hits.scroll(area, ScrollTarget::ForwardList);
        }
        Mode::Linear(_) => {
            hits.scroll(area, ScrollTarget::LinearList);
        }
        Mode::Chat(_) if picking_candidates => hits.scroll(area, ScrollTarget::ChatList),
        _ => {}
    }
    let inner_height = usize::from(area.height.saturating_sub(2));
    for (row, index) in item_rows {
        if row < inner_height {
            let target = match mode {
                Mode::Forward(_) => Target::ForwardItem(index),
                Mode::Linear(_) => Target::LinearItem(index),
                _ => Target::ChatCandidate(index),
            };
            hits.click(
                Rect::new(
                    area.x + 1,
                    area.y + 1 + row as u16,
                    area.width.saturating_sub(2),
                    1,
                ),
                target,
            );
        }
    }
    let mut block = panel(format!(" {title} "))
        .padding(ratatui::widgets::Padding::horizontal(inset))
        .border_style(Style::new().cyan())
        .title_bottom(border_keys(hint_items, area, hits));
    if let Some((pos, len)) = top_count {
        block = block.title_top(Line::raw(format!(" {pos}/{len} ")).right_aligned());
    }
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(head).block(block), area);
}
