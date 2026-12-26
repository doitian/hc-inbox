use std::ops::Range;

use ratatui::buffer::{Buffer, CellWidth};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;

use crate::app::{App, Closing, Effect, Focus, Mode, Tab};

const WHEEL_LINES: usize = 3;

#[derive(Debug, Clone, Copy)]
pub(crate) enum DetailMouse {
    Down(Position),
    Drag(DetailSelection),
    Copy(DetailSelection),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DetailSelection {
    anchor: Position,
    end: Position,
}

impl DetailSelection {
    fn rows(self, area: Rect) -> impl Iterator<Item = (u16, Range<u16>)> {
        let end = if self.end.y < area.top() {
            Position::new(area.left(), area.top())
        } else if self.end.y >= area.bottom() {
            Position::new(area.right() - 1, area.bottom() - 1)
        } else {
            Position::new(self.end.x.clamp(area.left(), area.right() - 1), self.end.y)
        };
        let (first, last) = if (self.anchor.y, self.anchor.x) <= (end.y, end.x) {
            (self.anchor, end)
        } else {
            (end, self.anchor)
        };
        (first.y..=last.y).map(move |y| {
            let left = if y == first.y { first.x } else { area.left() };
            let right = if y == last.y {
                last.x + 1
            } else {
                area.right()
            };
            (y, left..right)
        })
    }

    pub(crate) fn paint(self, buffer: &mut Buffer, area: Rect, style: Style) {
        if !area.contains(self.anchor) {
            return;
        }
        for (y, columns) in self.rows(area) {
            let left = grapheme_start(buffer, area.left(), columns.start, y);
            buffer.set_style(Rect::new(left, y, columns.end - left, 1), style);
        }
    }

    fn text(self, buffer: &Buffer, area: Rect) -> Option<String> {
        let mut out = String::new();
        for (i, (y, columns)) in self.rows(area).enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let mut x = grapheme_start(buffer, area.left(), columns.start, y);
            while x < columns.end {
                let symbol = buffer[(x, y)].symbol();
                out.push_str(symbol);
                x += symbol.cell_width().max(1);
            }
            out.truncate(out.trim_end_matches(' ').len());
        }
        (!out.trim().is_empty()).then_some(out)
    }
}

/// A click in the second cell of a wide grapheme still selects that grapheme.
fn grapheme_start(buffer: &Buffer, mut x: u16, column: u16, y: u16) -> u16 {
    while x < column {
        let next = x + buffer[(x, y)].symbol().cell_width().max(1);
        if next > column {
            break;
        }
        x = next;
    }
    x
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalKind {
    Confirmation,
    Popup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shortcut {
    Answer,
    Help,
    Review,
    Forward,
    CopyPrompt,
    Chat,
    Done,
    Dismiss,
    Linear,
    ToggleSelect,
    TogglePayload,
    NextTab,
    Quit,
    ConfirmYes,
    ConfirmCancel,
    Submit,
    Escape,
    AnswerTab,
    AnswerSpace,
    ChatPick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Shortcut(Shortcut),
    SelectTab(Tab),
    ClearNotice,
    SelectMessage(usize),
    OpenQuestion(usize),
    Review,
    Linear,
    CloseHelp,
    CloseConfirmation,
    AnswerQuestionTab(usize),
    AnswerChoice(usize),
    AnswerFocus(Focus),
    ForwardItem(usize),
    LinearItem(usize),
    ChatCandidate(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollTarget {
    MessageList,
    Detail,
    AnswerPrompt,
    AnswerChoices { other_overflow: bool },
    AnswerEditor,
    ForwardList,
    LinearList,
    ChatList,
}

#[derive(Debug, Default)]
pub(crate) struct HitMap {
    /// Active modal bounding box; a left click outside it cancels or closes the modal.
    pub modal: Option<(Rect, ModalKind)>,
    pub detail: Rect,
    clicks: Vec<(Rect, Target)>,
    scrolls: Vec<(Rect, ScrollTarget)>,
}

impl HitMap {
    pub fn click(&mut self, rect: Rect, target: Target) {
        if rect.width > 0 && rect.height > 0 {
            self.clicks.push((rect, target));
        }
    }

    pub fn scroll(&mut self, rect: Rect, target: ScrollTarget) {
        if rect.width > 0 && rect.height > 0 {
            self.scrolls.push((rect, target));
        }
    }

    fn click_at(&self, pos: Position) -> Option<Target> {
        self.clicks
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, target)| *target)
    }

    fn scroll_at(&self, pos: Position) -> Option<ScrollTarget> {
        self.scrolls
            .iter()
            .rev()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, target)| *target)
    }
}

impl App {
    pub(crate) fn take_detail_copy(&mut self, buffer: &Buffer) -> Option<String> {
        if let Some(DetailMouse::Copy(selection)) = self.detail_mouse {
            self.detail_mouse = None;
            let area = self.mouse.borrow().detail;
            if area.contains(selection.anchor) {
                return selection.text(buffer, area);
            }
        }
        None
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Effect> {
        let effect = self.on_mouse(mouse);
        self.drop_payload_view_unless_selected();
        effect
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> Option<Effect> {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (target, modal, in_detail) = {
                    let hits = self.mouse.borrow();
                    (hits.click_at(pos), hits.modal, hits.detail.contains(pos))
                };
                self.detail_mouse = in_detail.then_some(DetailMouse::Down(pos));
                if in_detail {
                    return None;
                }
                if let Some(target) = target {
                    return self.click_target(target);
                }
                if let Some((rect, kind)) = modal
                    && !rect.contains(pos)
                {
                    match kind {
                        ModalKind::Confirmation => self.confirmation = None,
                        ModalKind::Popup => {
                            if let Mode::Chat(chat) = &self.mode {
                                self.chat_recipients = chat.recipients.clone();
                            }
                            self.mode = Mode::Normal;
                        }
                    }
                }
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let anchor = match self.detail_mouse {
                    Some(DetailMouse::Down(anchor)) => anchor,
                    Some(DetailMouse::Drag(selection)) => selection.anchor,
                    _ => return None,
                };
                self.detail_mouse = Some(DetailMouse::Drag(DetailSelection { anchor, end: pos }));
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let anchor = match self.detail_mouse.take() {
                    Some(DetailMouse::Down(anchor)) if anchor == pos => {
                        let target = self.mouse.borrow().click_at(pos)?;
                        return self.click_target(target);
                    }
                    Some(DetailMouse::Down(anchor)) => anchor,
                    Some(DetailMouse::Drag(selection)) => selection.anchor,
                    _ => return None,
                };
                if anchor != pos {
                    self.detail_mouse =
                        Some(DetailMouse::Copy(DetailSelection { anchor, end: pos }));
                }
                None
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.detail_mouse = None;
                let down = mouse.kind == MouseEventKind::ScrollDown;
                let (scroll, modal) = {
                    let hits = self.mouse.borrow();
                    (hits.scroll_at(pos), hits.modal)
                };
                if mouse.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(modal, Some((rect, ModalKind::Popup)) if rect.contains(pos))
                    && let Mode::Answer(form) = &self.mode
                {
                    if form.sending.is_none() {
                        scroll_prompt(form, down);
                    }
                    return None;
                }
                let target = scroll?;
                self.scroll_target(target, down);
                None
            }
            _ => None,
        }
    }

    fn click_target(&mut self, target: Target) -> Option<Effect> {
        match target {
            Target::Shortcut(shortcut) => self.run_shortcut(shortcut),
            Target::SelectTab(tab) => {
                self.switch_tab(tab);
                None
            }
            Target::ClearNotice => {
                self.notice = None;
                None
            }
            Target::SelectMessage(index) => {
                self.select(index);
                None
            }
            Target::OpenQuestion(index) => self.open_question(index),
            Target::Review => self.review(),
            Target::Linear => self.linear_action(),
            Target::CloseHelp => {
                self.mode = Mode::Normal;
                None
            }
            Target::CloseConfirmation => {
                self.confirmation = None;
                None
            }
            Target::AnswerQuestionTab(index) => {
                if let Mode::Answer(form) = &mut self.mode
                    && form.sending.is_none()
                    && index != form.current
                {
                    form.go_to(index);
                }
                None
            }
            Target::AnswerChoice(index) => {
                if let Mode::Answer(form) = &mut self.mode
                    && form.sending.is_none()
                {
                    form.pick_choice(index);
                }
                None
            }
            Target::AnswerFocus(focus) => {
                if let Mode::Answer(form) = &mut self.mode
                    && form.sending.is_none()
                    && form.focus != focus
                {
                    form.focus = focus;
                    form.editor_scroll.set(0);
                }
                None
            }
            Target::ForwardItem(index) => {
                if let Mode::Forward(forward) = &mut self.mode {
                    let last = forward.matches().len().saturating_sub(1);
                    forward.cursor = index.min(last);
                }
                None
            }
            Target::LinearItem(index) => {
                if let Mode::Linear(linear) = &mut self.mode {
                    let last = linear
                        .choices(&self.linear_projects)
                        .len()
                        .saturating_sub(1);
                    linear.cursor = index.min(last);
                }
                None
            }
            Target::ChatCandidate(index) => {
                if let Mode::Chat(chat) = &mut self.mode {
                    let last = chat.candidates().len().saturating_sub(1);
                    chat.cursor = index.min(last);
                    chat.pick();
                    self.chat_recipients = chat.recipients.clone();
                }
                None
            }
        }
    }

    fn run_shortcut(&mut self, shortcut: Shortcut) -> Option<Effect> {
        match shortcut {
            Shortcut::Answer => self.start_answer(),
            Shortcut::Help => {
                self.mode = Mode::Help;
                None
            }
            Shortcut::Review => self.review(),
            Shortcut::Forward => self.open_forward(),
            Shortcut::CopyPrompt => self.copy_prompt(),
            Shortcut::Chat => self.open_chat(),
            Shortcut::Done => self.request_close(Closing::Done),
            Shortcut::Dismiss => self.request_close(Closing::Dismiss),
            Shortcut::Linear => self.linear_action(),
            Shortcut::ToggleSelect => {
                self.toggle_visual();
                None
            }
            Shortcut::TogglePayload => self.toggle_payload(),
            Shortcut::NextTab => {
                self.switch_tab(self.tab.next());
                None
            }
            Shortcut::Quit => Some(Effect::Quit),
            Shortcut::ConfirmYes => {
                let confirmed = self.confirmation.take()?;
                self.close_message(confirmed, true)
            }
            Shortcut::ConfirmCancel => {
                self.confirmation = None;
                None
            }
            Shortcut::Submit => self.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Shortcut::Escape => self.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Shortcut::AnswerTab | Shortcut::ChatPick => {
                self.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            }
            Shortcut::AnswerSpace => {
                self.on_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE))
            }
        }
    }

    fn scroll_target(&mut self, target: ScrollTarget, down: bool) {
        match target {
            ScrollTarget::MessageList => self.move_by(if down { 1 } else { -1 }),
            ScrollTarget::Detail => {
                let step = self.detail_page.get().clamp(1, WHEEL_LINES as u16);
                let next = if down {
                    self.detail_scroll
                        .get()
                        .saturating_add(step)
                        .min(self.detail_max.get())
                } else {
                    self.detail_scroll.get().saturating_sub(step)
                };
                self.detail_scroll.set(next);
            }
            ScrollTarget::AnswerPrompt => {
                if let Mode::Answer(form) = &self.mode
                    && form.sending.is_none()
                {
                    scroll_prompt(form, down);
                }
            }
            ScrollTarget::AnswerChoices { other_overflow } => {
                if let Mode::Answer(form) = &mut self.mode
                    && form.sending.is_none()
                {
                    if form.focus == Focus::Other && other_overflow {
                        scroll_editor(form, down);
                    } else {
                        let other = form.other_index();
                        let entry = &mut form.entries[form.current];
                        entry.cursor = if down {
                            (entry.cursor + 1).min(other)
                        } else {
                            entry.cursor.saturating_sub(1)
                        };
                        if form.focus == Focus::Other {
                            form.focus = Focus::Choices;
                            form.editor_scroll.set(0);
                        }
                    }
                }
            }
            ScrollTarget::AnswerEditor => {
                if let Mode::Answer(form) = &self.mode
                    && form.sending.is_none()
                    && form.focus != Focus::Choices
                {
                    scroll_editor(form, down);
                }
            }
            ScrollTarget::ForwardList => {
                if let Mode::Forward(forward) = &mut self.mode {
                    let last = forward.matches().len().saturating_sub(1);
                    forward.cursor = if down {
                        (forward.cursor + 1).min(last)
                    } else {
                        forward.cursor.saturating_sub(1)
                    };
                }
            }
            ScrollTarget::LinearList => {
                if let Mode::Linear(linear) = &mut self.mode {
                    let last = linear
                        .choices(&self.linear_projects)
                        .len()
                        .saturating_sub(1);
                    linear.cursor = if down {
                        (linear.cursor + 1).min(last)
                    } else {
                        linear.cursor.saturating_sub(1)
                    };
                }
            }
            ScrollTarget::ChatList => {
                if let Mode::Chat(chat) = &mut self.mode
                    && chat.mention().is_some()
                {
                    let last = chat.candidates().len().saturating_sub(1);
                    chat.cursor = if down {
                        (chat.cursor + 1).min(last)
                    } else {
                        chat.cursor.saturating_sub(1)
                    };
                }
            }
        }
    }
}

fn scroll_prompt(form: &crate::app::Answering, down: bool) {
    let step = form.prompt_page.get().clamp(1, WHEEL_LINES);
    let scroll = form.prompt_scroll.get();
    form.prompt_scroll.set(if down {
        scroll.saturating_add(step)
    } else {
        scroll.saturating_sub(step)
    });
}

fn scroll_editor(form: &crate::app::Answering, down: bool) {
    let step = form.editor_page.get().clamp(1, WHEEL_LINES);
    let scroll = form.editor_scroll.get();
    form.editor_scroll.set(if down {
        scroll.saturating_sub(step)
    } else {
        scroll.saturating_add(step)
    });
}
