use ratatui::Frame;
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};

use super::{clean, panel, popup, shortcuts, window, wrapped};
use crate::app::{Answering, Focus};

fn hint(form: &Answering, width: u16) -> Line<'static> {
    if form.sending.is_some() {
        return Line::from("sending…  esc close").yellow();
    }
    let question = form.question();
    let blank_free_text = question.choices.is_empty() && form.entry().other.trim().is_empty();
    let on_other = !question.choices.is_empty() && form.entry().cursor == form.other_index();
    let needs_text = on_other && form.entry().other.trim().is_empty();
    let mut keys = vec![(
        "enter",
        if blank_free_text {
            if form.finishes_here() {
                "finish"
            } else {
                "skip"
            }
        } else if needs_text {
            "edit"
        } else {
            "send"
        },
    )];
    if !question.choices.is_empty() {
        if form.focus == Focus::Choices {
            if on_other {
                keys.push(("space", "edit"));
            } else if question.multi {
                keys.push(("space", "pick"));
            }
        }
        keys.push((
            "tab",
            if form.focus == Focus::Note {
                "choices"
            } else {
                "note"
            },
        ));
    }
    if form.questions.len() > 1 {
        keys.push(("←/→", "question"));
    }
    if form.focus == Focus::Choices {
        keys.push(("j/k", "move"));
    }
    let back = form.focus != Focus::Choices && !question.choices.is_empty();
    keys.push(("esc", if back { "back" } else { "cancel" }));
    let mut line = shortcuts(&keys, width.saturating_sub(2)).fg(Color::Reset);
    line.spans.insert(0, Span::raw(" "));
    line.push_span(" ");
    line
}

fn divider(label: &str, width: usize, active: bool) -> Line<'static> {
    let style = if active {
        Style::new().cyan().bold()
    } else {
        Style::new().dark_gray()
    };
    let mut line = Line::from(Span::styled(format!("─ {label} "), style));
    line.push_span(Span::raw("─".repeat(width.saturating_sub(line.width()))).dark_gray());
    line
}

fn input(text: &str, focused: bool, width: usize) -> Vec<Line<'static>> {
    let mut text = clean(text);
    if focused {
        text.push('▏');
    }
    wrapped(&text, width, Style::new())
}

fn choices(form: &Answering, width: usize, rows: usize) -> Vec<Line<'static>> {
    let q = form.question();
    let entry = form.entry();
    let mut lines = Vec::new();
    let mut cursor = 0;
    for index in 0..=form.other_index() {
        let current = index == entry.cursor;
        let focused = current && form.focus != Focus::Note;
        let other = index == form.other_index();
        let mark = match (q.multi, other) {
            (true, true) => " + ",
            (true, false) if entry.picked[index] => "[x]",
            (true, false) => "[ ]",
            (false, _) if current => "●",
            (false, _) => "○",
        };
        let pointer = if focused {
            "›"
        } else if current && q.multi {
            "·"
        } else {
            " "
        };
        let prefix = format!("{pointer} {mark} ");
        let indent = prefix.chars().count();
        let text = match q.choices.get(index) {
            Some(choice) if q.recommended.as_ref() == Some(choice) => {
                format!("{}  (recommended)", clean(choice))
            }
            Some(choice) => clean(choice),
            None if form.focus == Focus::Other => format!("Other: {}▏", clean(&entry.other)),
            None if entry.other.is_empty() => "Other…".to_string(),
            None => format!("Other: {}", clean(&entry.other)),
        };
        let style = if focused {
            Style::new().cyan().bold()
        } else {
            Style::new()
        };
        let parts = wrapped(&text, width.saturating_sub(indent), style);
        if current {
            // A tall option starts at its label, but typed text follows the caret.
            let visible = if form.focus == Focus::Other {
                parts.len()
            } else {
                parts.len().min(rows)
            };
            cursor = lines.len() + visible - 1;
        }
        for (i, mut part) in parts.into_iter().enumerate() {
            let prefix = if i == 0 {
                prefix.clone()
            } else {
                " ".repeat(indent)
            };
            part.spans.insert(0, Span::styled(prefix, style));
            lines.push(part);
        }
    }
    let shown = window(lines.len(), cursor, rows);
    lines.drain(shown).collect()
}

fn border(form: &Answering, width: u16, compact: bool) -> Block<'static> {
    let several = form.questions.len() > 1;
    let title = if compact {
        format!(" {} ", clean(&form.question().prompt))
    } else if several {
        format!(" Answer {}/{} ", form.current + 1, form.questions.len())
    } else {
        " Answer ".to_string()
    };
    let title = Line::from(title);
    let space = usize::from(width).saturating_sub(title.width());
    let mut block = panel(title)
        .title_bottom(hint(form, width))
        .border_style(Style::new().cyan());
    if several {
        let tab_width = form.questions.len().to_string().len() + 3;
        let count = space / tab_width;
        if count == 0 {
            return block;
        }
        let tabs = window(form.questions.len(), form.current, count).map(|index| {
            let mark = if form.answered[index] { "✓" } else { "" };
            let tab = Span::raw(format!(" {}{mark} ", index + 1));
            if index == form.current {
                tab.reversed().bold()
            } else {
                tab
            }
        });
        block = block.title_top(Line::from_iter(tabs).right_aligned());
    }

    block
}

pub(super) fn render(frame: &mut Frame, form: &Answering) {
    let screen = frame.area();
    let width = popup(screen, 1).width.saturating_sub(2);
    let inset = u16::from(width >= 40);
    let columns = usize::from(width - 2 * inset);
    let q = form.question();
    // Keep the editor and the current choice on screen before spending rows on headings.
    let available = usize::from(screen.height.saturating_sub(4)).max(1);
    // The prompt must survive a switch to the note even with only three body rows.
    let compact = available < 4;
    let has_choices = !q.choices.is_empty();
    let note = form.focus == Focus::Note;
    let show_note = has_choices && (note || !compact);
    let show_choices = has_choices && (!note || available >= 3);
    let mut free = available - usize::from(show_choices) - usize::from(show_note || !has_choices);
    let mut body = Vec::new();
    let note_heading = show_note && free > 0;
    free -= usize::from(note_heading);
    if !compact {
        let mut prompt = wrapped(&clean(&q.prompt), columns, Style::new().bold());
        let limit = free.div_ceil(2);
        if prompt.len() > limit {
            prompt.truncate(limit);
            let last = &mut prompt[limit - 1].spans[0];
            let end = last
                .styled_graphemes(Style::new())
                .last()
                .map_or(0, |g| last.content.len() - g.symbol.len());
            last.content.to_mut().truncate(end);
            last.content.to_mut().push('…');
        }
        free -= prompt.len();
        body.extend(prompt);
    }
    let heading = free > 0;
    free -= usize::from(heading);
    if !compact && let Some(context) = &q.context {
        let spare = free.saturating_sub(q.choices.len()).min(2);
        let context = context
            .lines()
            .flat_map(|line| wrapped(&clean(line.trim_end()), columns, Style::new().dark_gray()))
            .take(spare);
        for line in context {
            body.push(line);
            free -= 1;
        }
    }
    if !has_choices {
        if heading {
            body.push(divider("Your answer", columns, true));
        }
        let text = input(&form.entry().other, true, columns);
        body.extend(text.into_iter().rev().take(free + 1).rev());
    } else {
        let text = if !note && form.entry().note.is_empty() {
            vec![Line::from("Tab to add a note").dark_gray()]
        } else {
            input(&form.entry().note, note, columns)
        };
        let extra = (text.len() - 1).min(if note { free.div_ceil(2) } else { 1.min(free) });
        if show_choices {
            let rows = free + 1 - extra;
            if heading {
                let mut label = if q.multi {
                    "Choose one or more"
                } else {
                    "Choose one"
                }
                .to_string();
                let count = q.choices.len() + 1;
                if count > rows {
                    label.push_str(&format!("  {}/{count}", form.entry().cursor + 1));
                }
                body.push(divider(&label, columns, !note));
            }
            body.extend(choices(form, columns, rows));
        }
        if note_heading {
            body.push(divider("Note (optional)", columns, note));
        }
        if show_note {
            body.extend(text.into_iter().rev().take(1 + extra).rev());
        }
    }
    let area = popup(screen, body.len() as u16 + 2);
    frame.render_widget(Clear, area);
    let block = border(form, width, compact).padding(Padding::horizontal(inset));
    frame.render_widget(Paragraph::new(body).block(block), area);
}
