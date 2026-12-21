use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use crate::app::{App, Closing, Effect, Focus, Mode};

const WHEEL_LINES: usize = 3;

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
    TogglePayload,
    ToggleAll,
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
    ClearNotice,
    SelectMessage(usize),
    OpenQuestion(usize),
    Review,
    CloseHelp,
    CloseConfirmation,
    AnswerQuestionTab(usize),
    AnswerChoice(usize),
    AnswerFocus(Focus),
    ForwardItem(usize),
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
    ChatList,
}

#[derive(Debug, Default)]
pub(crate) struct HitMap {
    /// Active modal bounding box; a left click outside it cancels or closes the modal.
    pub modal: Option<(Rect, ModalKind)>,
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
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Option<Effect> {
        let effect = self.on_mouse(mouse);
        self.drop_payload_view_unless_selected();
        effect
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> Option<Effect> {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (target, modal) = {
                    let hits = self.mouse.borrow();
                    (hits.click_at(pos), hits.modal)
                };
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
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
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
                    let multi = form.question().multi;
                    let other = form.other_index();
                    let clamped = index.min(other);
                    form.entries[form.current].cursor = clamped;
                    if clamped == other {
                        if form.focus != Focus::Other {
                            form.focus = Focus::Other;
                            form.editor_scroll.set(0);
                        }
                    } else {
                        if form.focus != Focus::Choices {
                            form.focus = Focus::Choices;
                            form.editor_scroll.set(0);
                        }
                        if multi {
                            let picked = &mut form.entries[form.current].picked[clamped];
                            *picked = !*picked;
                        }
                    }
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
            Shortcut::TogglePayload => self.toggle_payload(),
            Shortcut::ToggleAll => {
                self.pin_selection();
                self.show_all = !self.show_all;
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
