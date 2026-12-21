use std::cell::Cell;
use std::ops::Range;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};

use super::{border_keys, clean, divider, hint_item, panel, popup, window, wrapped};
use crate::app::{Answering, Focus};
use crate::mouse::{HitMap, ModalKind, ScrollTarget, Shortcut, Target};

fn hint(
    form: &Answering,
    area: Rect,
    prompt_scrollable: bool,
    editor_scrollable: bool,
    hits: &mut HitMap,
) -> Line<'static> {
    if form.sending.is_some() {
        let prefix = "sending…  ";
        let close = "esc close";
        let width = usize::from(area.width.saturating_sub(2));
        let prefix_width = Line::raw(prefix).width();
        if area.height >= 2 && width >= prefix_width + close.len() {
            hits.click(
                Rect::new(
                    area.x + 1 + prefix_width as u16,
                    area.y + area.height - 1,
                    close.len() as u16,
                    1,
                ),
                Target::Shortcut(Shortcut::Escape),
            );
        }
        return Line::from("sending…  esc close").yellow();
    }
    let question = form.question();
    let blank_free_text = question.choices.is_empty() && form.entry().other.trim().is_empty();
    let on_other = !question.choices.is_empty() && form.entry().cursor == form.other_index();
    let needs_text = on_other && form.entry().other.trim().is_empty();
    let mut keys = vec![hint_item(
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
        Some(Shortcut::Submit),
    )];
    if !question.choices.is_empty() {
        if form.focus == Focus::Choices {
            if on_other {
                keys.push(hint_item("space", "edit", Some(Shortcut::AnswerSpace)));
            } else if question.multi {
                keys.push(hint_item("space", "pick", Some(Shortcut::AnswerSpace)));
            }
        }
        keys.push(hint_item(
            "tab",
            if form.focus == Focus::Note {
                "choices"
            } else {
                "note"
            },
            Some(Shortcut::AnswerTab),
        ));
    }
    if form.questions.len() > 1 {
        keys.push(hint_item("←/→", "question", None));
    }
    if form.focus == Focus::Choices {
        if prompt_scrollable {
            keys.push(hint_item("pgup/pgdn", "scroll", None));
        }
    } else {
        if editor_scrollable {
            keys.push(hint_item("pgup/pgdn", "scroll", None));
        }
        if prompt_scrollable {
            keys.push(hint_item("ctrl-pgup/pgdn", "prompt", None));
        }
    }
    if form.focus == Focus::Choices {
        keys.push(hint_item("j/k", "move", None));
    }
    let back = form.focus != Focus::Choices && !question.choices.is_empty();
    keys.push(hint_item(
        "esc",
        if back { "back" } else { "cancel" },
        Some(Shortcut::Escape),
    ));
    border_keys(&keys, area, hits)
}

fn input(text: &str, focused: bool, width: usize) -> Vec<Line<'static>> {
    let mut text = clean(text);
    if focused {
        text.push('▏');
    }
    wrapped(&text, width, Style::new())
}

fn top_window(lines: &[Line<'static>], rows: usize, scroll: &Cell<usize>) -> Vec<Line<'static>> {
    if lines.is_empty() {
        scroll.set(0);
        return Vec::new();
    }
    if rows == 0 {
        return Vec::new();
    }
    let rows = rows.min(lines.len());
    let max = lines.len() - rows;
    let top = scroll.get().min(max);
    scroll.set(top);
    lines[top..top + rows].to_vec()
}

/// Shows the end of the text, or rows further up when the user scrolls back.
fn tail_window(
    lines: &[Line<'static>],
    rows: usize,
    scroll_up: &Cell<usize>,
) -> Vec<Line<'static>> {
    if rows == 0 || lines.is_empty() {
        scroll_up.set(0);
        return Vec::new();
    }
    let rows = rows.min(lines.len());
    let max = lines.len() - rows;
    let up = scroll_up.get().min(max);
    scroll_up.set(up);
    let end = lines.len() - up;
    lines[end - rows..end].to_vec()
}

struct ChoiceLines {
    lines: Vec<Line<'static>>,
    owners: Vec<usize>,
    current: Range<usize>,
    other: Range<usize>,
}

fn choice_lines(form: &Answering, width: usize) -> ChoiceLines {
    let q = form.question();
    let entry = form.entry();
    let mut lines = Vec::new();
    let mut owners = Vec::new();
    let mut current = 0..0;
    let mut other = 0..0;
    for index in 0..=form.other_index() {
        let is_current = index == entry.cursor;
        let focused = is_current && form.focus != Focus::Note;
        let is_other = index == form.other_index();
        let mark = match (q.multi, is_other) {
            (true, true) => " + ",
            (true, false) if entry.picked[index] => "[x]",
            (true, false) => "[ ]",
            (false, _) if is_current => "●",
            (false, _) => "○",
        };
        let pointer = if focused {
            "›"
        } else if is_current && q.multi {
            "·"
        } else {
            " "
        };
        let mut prefix = if is_other {
            format!("{pointer} {mark} o. ")
        } else {
            format!("{pointer} {mark} {}. ", index + 1)
        };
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
        let start = lines.len();
        for (i, mut part) in parts.into_iter().enumerate() {
            let prefix = if i == 0 {
                std::mem::take(&mut prefix)
            } else {
                " ".repeat(indent)
            };
            part.spans.insert(0, Span::styled(prefix, style));
            lines.push(part);
            owners.push(index);
        }
        let end = lines.len();
        if is_current {
            current = start..end;
        }
        if is_other {
            other = start..end;
        }
    }
    ChoiceLines {
        lines,
        owners,
        current,
        other,
    }
}

fn choices(
    form: &Answering,
    layout: &ChoiceLines,
    rows: usize,
) -> (Vec<Line<'static>>, Vec<usize>, bool) {
    if rows == 0 {
        return (Vec::new(), Vec::new(), !layout.lines.is_empty());
    }
    if form.focus == Focus::Other {
        let overflow = layout.other.len() > rows;
        let max = layout.other.len().saturating_sub(rows);
        let up = form.editor_scroll.get().min(max);
        form.editor_scroll.set(up);
        let end = layout.other.end.saturating_sub(up);
        let start = end.saturating_sub(rows);
        (
            layout.lines[start..end].to_vec(),
            layout.owners[start..end].to_vec(),
            overflow,
        )
    } else {
        let visible = layout.current.len().min(rows);
        let cursor = if layout.current.is_empty() {
            0
        } else {
            layout.current.start + visible.saturating_sub(1)
        };
        let shown = window(layout.lines.len(), cursor, rows);
        let overflow = layout.lines.len() > rows;
        (
            layout.lines[shown.clone()].to_vec(),
            layout.owners[shown].to_vec(),
            overflow,
        )
    }
}

fn title_markers(note_hidden: bool, scrollable: bool) -> String {
    let mut markers = Vec::new();
    if note_hidden {
        markers.push("· note");
    }
    if scrollable {
        markers.push("↕");
    }
    markers.join(" ")
}

fn composed_title(
    form: &Answering,
    prompt: Option<&str>,
    note_hidden: bool,
    scrollable: bool,
    width: u16,
) -> String {
    let markers = title_markers(note_hidden, scrollable);
    let fits = |title: &str| Line::from(title).width() <= usize::from(width);
    if let Some(prompt) = prompt {
        let title = if markers.is_empty() {
            format!(" {prompt} ")
        } else {
            format!(" {prompt} {markers} ")
        };
        if fits(&title) {
            return title;
        }
        let compact: String = markers.chars().filter(|c| !c.is_whitespace()).collect();
        return if fits(&compact) { compact } else { title };
    }
    let several = form.questions.len() > 1;
    let label = if several {
        format!("Answer {}/{}", form.current + 1, form.questions.len())
    } else {
        "Answer".to_string()
    };
    let number = several.then(|| format!("{}/{}", form.current + 1, form.questions.len()));
    let mut candidates = Vec::new();
    if markers.is_empty() {
        candidates.push(format!(" {label} "));
        if let Some(number) = &number {
            candidates.push(format!(" {number} "));
        }
    } else {
        candidates.push(format!(" {label} {markers} "));
        if let Some(number) = &number {
            candidates.push(format!(" {number} {markers} "));
        }
        candidates.push(format!(" {markers} "));
        candidates.push(markers.chars().filter(|c| !c.is_whitespace()).collect());
    }
    candidates
        .iter()
        .find(|title| fits(title))
        .cloned()
        .unwrap_or_else(|| candidates.last().cloned().unwrap_or_default())
}

fn title_prompt_window(
    form: &Answering,
    prompt: &str,
    width: u16,
    note_hidden: bool,
) -> (String, bool) {
    let markers = title_markers(note_hidden, true);
    let overhead = 3 + Line::from(markers.as_str()).width();
    let columns = usize::from(width).saturating_sub(overhead).max(2);
    let lines = wrapped(prompt, columns, Style::new().bold());
    let max = lines.len().saturating_sub(1);
    let top = form.prompt_scroll.get().min(max);
    form.prompt_scroll.set(top);
    let line = lines[top]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    (line, lines.len() > 1)
}

fn border(
    form: &Answering,
    area: Rect,
    prompt_scrollable: bool,
    editor_scrollable: bool,
    title_prompt: Option<&str>,
    note_hidden: bool,
    hits: &mut HitMap,
) -> Block<'static> {
    let width = area.width.saturating_sub(2);
    let title = Line::from(composed_title(
        form,
        title_prompt,
        note_hidden,
        prompt_scrollable || editor_scrollable,
        width,
    ));
    let several = form.questions.len() > 1;
    let space = usize::from(width).saturating_sub(title.width());
    let mut block = panel(title)
        .title_bottom(hint(form, area, prompt_scrollable, editor_scrollable, hits))
        .border_style(Style::new().cyan());
    if several {
        let tab_width = form.questions.len().to_string().len() + 3;
        let count = space / tab_width;
        if count == 0 {
            return block;
        }
        let tabs: Vec<(usize, Span<'static>)> = window(form.questions.len(), form.current, count)
            .map(|index| {
                let mark = if form.answered[index] { "✓" } else { "" };
                let tab = Span::raw(format!(" {}{mark} ", index + 1));
                let styled = if index == form.current {
                    tab.reversed().bold()
                } else if form.answered[index] {
                    tab.green()
                } else {
                    tab
                };
                (index, styled)
            })
            .collect();
        let line = Line::from_iter(tabs.iter().map(|(_, span)| span.clone())).right_aligned();
        if form.sending.is_none() && area.width >= 2 && area.height >= 1 {
            let total_width = line.width() as u16;
            let mut x = area.x + 1 + width.saturating_sub(total_width);
            for (index, span) in &tabs {
                let w = span.width() as u16;
                hits.click(
                    Rect::new(x, area.y, w, 1),
                    Target::AnswerQuestionTab(*index),
                );
                x = x.saturating_add(w);
            }
        }
        block = block.title_top(line);
    }

    block
}

pub(super) fn render(frame: &mut Frame, form: &Answering, hits: &mut HitMap) {
    let screen = frame.area();
    let width = popup(screen, 1).width.saturating_sub(2);
    let inset = u16::from(width >= 40);
    let columns = usize::from(width - 2 * inset);
    let q = form.question();
    let available = usize::from(screen.height.saturating_sub(2)).max(1);
    let has_choices = !q.choices.is_empty();
    let note = form.focus == Focus::Note;

    let prompt_text = clean(&q.prompt);
    let prompt = wrapped(&prompt_text, columns, Style::new().bold());
    let choice_layout = has_choices.then(|| choice_lines(form, columns));
    let current_rows = choice_layout
        .as_ref()
        .map_or(0, |layout| layout.current.len().max(1));
    let note_min = usize::from(has_choices && note);
    let choice_reserve = if has_choices {
        let cap = available.saturating_sub(note_min + usize::from(available > 1));
        current_rows.min(cap)
    } else {
        0
    };
    let below_min = if has_choices {
        choice_reserve + note_min
    } else {
        1
    };
    let prompt_rows = prompt.len().min(available.saturating_sub(below_min));
    let mut body = top_window(&prompt, prompt_rows, &form.prompt_scroll);
    form.prompt_page.set(prompt_rows.max(1));
    let title_mode = prompt_rows == 0 && !prompt.is_empty();
    let mut left = available - prompt_rows;
    if prompt_rows == prompt.len()
        && let Some(context) = &q.context
    {
        let spare = left.saturating_sub(below_min).min(2);
        let context: Vec<_> = context
            .lines()
            .flat_map(|line| wrapped(&clean(line.trim_end()), columns, Style::new().dark_gray()))
            .take(spare)
            .collect();
        left -= context.len();
        body.extend(context);
    }
    let prompt_end = body.len();

    if !has_choices {
        let editor_start = body.len();
        let heading = left > 1;
        if heading {
            left -= 1;
            body.push(divider("Your answer", columns, true));
        }
        let text = input(&form.entry().other, true, columns);
        let editor_overflow = text.len() > left;
        form.editor_page.set(left.max(1));
        body.extend(tail_window(&text, left, &form.editor_scroll));
        let editor_end = body.len();
        let (title_prompt, prompt_overflow) = if title_mode {
            let (line, overflow) = title_prompt_window(form, &prompt_text, width, false);
            (Some(line), overflow)
        } else {
            (None, prompt.len() > prompt_rows)
        };
        let area = popup(screen, body.len() as u16 + 2);
        hits.modal = Some((area, ModalKind::Popup));
        let row_rect = |rows: Range<usize>| body_rect(area, rows);
        if title_mode && area.height >= 1 {
            hits.scroll(
                Rect::new(area.x, area.y, area.width, 1),
                ScrollTarget::AnswerPrompt,
            );
        }
        hits.scroll(row_rect(0..prompt_end), ScrollTarget::AnswerPrompt);
        hits.scroll(
            row_rect(editor_start..editor_end),
            ScrollTarget::AnswerEditor,
        );
        let block = border(
            form,
            area,
            prompt_overflow,
            editor_overflow,
            title_prompt.as_deref(),
            false,
            hits,
        )
        .padding(Padding::horizontal(inset));
        render_popup(frame, area, body, block);
    } else {
        let note_text = if !note && form.entry().note.is_empty() {
            vec![Line::from("Tab to add a note").dark_gray()]
        } else {
            input(&form.entry().note, note, columns)
        };
        let choice_keep = current_rows.min(left.saturating_sub(note_min));
        let max_note_rows = left.saturating_sub(choice_keep);
        let note_rows = if note {
            let cap = left.saturating_sub(1).max(usize::from(left > 0));
            let share = cap.div_ceil(2).max(1);
            note_text.len().min(share).min(cap).min(max_note_rows)
        } else if !form.entry().note.is_empty() {
            note_text.len().min(2).min(max_note_rows)
        } else {
            note_text.len().min(1).min(max_note_rows)
        };
        left -= note_rows;
        let note_heading = note_rows > 0 && left > choice_keep;
        if note_heading {
            left -= 1;
        }
        let choices_heading = left > choice_keep;
        if choices_heading {
            left -= 1;
        }
        let choices_rows = left;
        let mut choices_overflow = false;
        let choices_start = body.len();
        let mut choice_heading_row = None;
        let mut choice_row_owners = Vec::new();
        if choices_rows > 0 {
            if choices_heading {
                choice_heading_row = Some(body.len());
                let mut label = if q.multi {
                    "Choose one or more"
                } else {
                    "Choose one"
                }
                .to_string();
                let count = q.choices.len() + 1;
                if count > choices_rows {
                    label.push_str(&format!("  {}/{count}", form.entry().cursor + 1));
                }
                body.push(divider(&label, columns, !note));
            }
            let (lines, owners, overflow) =
                choices(form, choice_layout.as_ref().unwrap(), choices_rows);
            choices_overflow = overflow;
            let base = body.len();
            choice_row_owners = owners
                .into_iter()
                .enumerate()
                .map(|(i, owner)| (base + i, owner))
                .collect();
            body.extend(lines);
        }
        let choices_end = body.len();
        let note_start = body.len();
        if note_heading {
            body.push(divider("Note (optional)", columns, note));
        }
        let editor_overflow = match form.focus {
            Focus::Note => note_text.len() > note_rows,
            Focus::Other => choices_overflow,
            Focus::Choices => false,
        };
        form.editor_page.set(match form.focus {
            Focus::Note => note_rows.max(1),
            Focus::Other | Focus::Choices => choices_rows.max(1),
        });
        if note_rows > 0 {
            if note {
                body.extend(tail_window(&note_text, note_rows, &form.editor_scroll));
            } else {
                let start = note_text.len().saturating_sub(note_rows);
                body.extend(note_text[start..].iter().cloned());
            }
        }
        let note_end = body.len();
        let note_hidden = !note && !form.entry().note.trim().is_empty() && note_rows == 0;
        let (title_prompt, prompt_overflow) = if title_mode {
            let (line, overflow) = title_prompt_window(form, &prompt_text, width, note_hidden);
            (Some(line), overflow)
        } else {
            (None, prompt.len() > prompt_rows)
        };
        let area = popup(screen, body.len() as u16 + 2);
        hits.modal = Some((area, ModalKind::Popup));
        let row_rect = |rows: Range<usize>| body_rect(area, rows);
        if title_mode && area.height >= 1 {
            hits.scroll(
                Rect::new(area.x, area.y, area.width, 1),
                ScrollTarget::AnswerPrompt,
            );
        }
        hits.scroll(row_rect(0..prompt_end), ScrollTarget::AnswerPrompt);
        hits.scroll(
            row_rect(choices_start..choices_end),
            ScrollTarget::AnswerChoices {
                other_overflow: choices_overflow,
            },
        );
        if let Some(row) = choice_heading_row {
            hits.click(row_rect(row..row + 1), Target::AnswerFocus(Focus::Choices));
        }
        for (row, owner) in choice_row_owners {
            hits.click(row_rect(row..row + 1), Target::AnswerChoice(owner));
        }
        hits.click(
            row_rect(note_start..note_end),
            Target::AnswerFocus(Focus::Note),
        );
        hits.scroll(row_rect(note_start..note_end), ScrollTarget::AnswerEditor);
        let block = border(
            form,
            area,
            prompt_overflow,
            editor_overflow,
            title_prompt.as_deref(),
            note_hidden,
            hits,
        )
        .padding(Padding::horizontal(inset));
        render_popup(frame, area, body, block);
    }
}

fn body_rect(area: Rect, rows: Range<usize>) -> Rect {
    let inner_rows = usize::from(area.height.saturating_sub(2));
    let start = rows.start.min(inner_rows);
    let end = rows.end.min(inner_rows);
    Rect::new(
        area.x.saturating_add(1),
        area.y.saturating_add(1).saturating_add(start as u16),
        area.width.saturating_sub(2),
        (end - start) as u16,
    )
}

fn render_popup(frame: &mut Frame, area: Rect, body: Vec<Line<'static>>, block: Block<'static>) {
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(body).block(block), area);
}
