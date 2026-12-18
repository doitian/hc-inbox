//! The inbox's state and what each key does to it. Nothing here does I/O: keys and updates
//! return an [`Effect`] for the loop to carry out.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hc_inbox_proto::{
    Address, AddressKind, Answer, AnswerRequest, Message, Op, PatchRequest, Question, ReplyRequest,
    Resolution, ReviewRequest, Status,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::review::{self, Outcome, ReviewEvent};
use crate::worker::{Agent, Job, Request, Update};

#[derive(Debug)]
pub enum Effect {
    Quit,
    Job(Job),
    Review {
        message: Box<Message>,
        token: u64,
        cancel: Arc<AtomicBool>,
    },
    LoadAgents,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    Live,
    Lost(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub text: String,
    pub error: bool,
}

/// Picking among a question's choices. The entry after the last choice is free text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choose {
    pub id: String,
    /// The message's version when the prompt opened: the answer is sent against it, so a
    /// change made meanwhile is a conflict rather than overwritten.
    pub version: u64,
    pub question: Question,
    pub cursor: usize,
    pub picked: Vec<bool>,
}

impl Choose {
    pub fn other_index(&self) -> usize {
        self.question.choices.len()
    }
}

/// An answer being put together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub id: String,
    /// As [`Choose::version`].
    pub version: u64,
    pub question: Question,
    pub selected: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Typing {
    /// Free text: the whole answer to a question without choices, or the "other" of one with.
    Other(Draft),
    /// The optional note on the choices picked.
    Note(Draft),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub id: String,
    /// As [`Choose::version`].
    pub version: u64,
    pub query: String,
    /// `None` until hc has listed them.
    pub agents: Option<Result<Vec<Agent>, String>>,
    pub cursor: usize,
}

impl Forward {
    pub fn matches(&self) -> Vec<&Agent> {
        let Some(Ok(agents)) = &self.agents else {
            return Vec::new();
        };
        let query = self.query.to_lowercase();
        agents
            .iter()
            .filter(|agent| {
                let fields = [
                    Some(agent.address.as_str()),
                    agent.name.as_deref(),
                    agent.agent.as_deref(),
                    agent.place.as_deref(),
                ];
                query.split_whitespace().all(|word| {
                    fields
                        .iter()
                        .flatten()
                        .any(|field| field.to_lowercase().contains(word))
                })
            })
            .collect()
    }

    /// The highlighted agent, else the query read as an address (`bot:triage`, `hc:t12`) or as
    /// an hc terminal.
    fn target(&self) -> Option<Address> {
        let query = self.query.trim();
        if query.contains(':') {
            return query.parse().ok();
        }
        if let Some(agent) = self.matches().get(self.cursor) {
            return Some(Address {
                kind: AddressKind::Hc,
                address: Some(agent.address.clone()),
                name: agent.name.clone(),
            });
        }
        (!query.is_empty()).then(|| Address::new(AddressKind::Hc, query))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Help,
    Choose(Choose),
    Text { typing: Typing, text: String },
    Forward(Forward),
}

#[derive(Debug)]
pub struct App {
    /// The most recently updated first.
    messages: Vec<Message>,
    pub show_all: bool,
    selected: Option<String>,
    /// Where the selection was, for when its message leaves the list.
    selected_index: usize,
    pub mode: Mode,
    pub notice: Option<Notice>,
    pub connection: Connection,
    reviews: HashMap<String, Waiting>,
    next_token: u64,
    pub detail_scroll: u16,
}

impl App {
    pub fn new(show_all: bool) -> Self {
        Self {
            messages: Vec::new(),
            show_all,
            selected: None,
            selected_index: 0,
            mode: Mode::Normal,
            notice: None,
            connection: Connection::Connecting,
            reviews: HashMap::new(),
            next_token: 0,
            detail_scroll: 0,
        }
    }

    pub fn visible(&self) -> Vec<&Message> {
        self.messages
            .iter()
            .filter(|message| self.show_all || message.status == Status::Pending)
            .collect()
    }

    pub fn selected_position(&self) -> Option<usize> {
        let visible = self.visible();
        if visible.is_empty() {
            return None;
        }
        let by_id = self
            .selected
            .as_ref()
            .and_then(|id| visible.iter().position(|message| &message.id == id));
        Some(by_id.unwrap_or(self.selected_index.min(visible.len() - 1)))
    }

    pub fn selected(&self) -> Option<&Message> {
        let position = self.selected_position()?;
        self.visible().get(position).copied()
    }

    pub fn message(&self, id: &str) -> Option<&Message> {
        self.messages.iter().find(|message| message.id == id)
    }

    pub fn is_reviewing(&self, id: &str) -> bool {
        self.reviews.contains_key(id)
    }

    fn select(&mut self, position: usize) {
        let visible = self.visible();
        if visible.is_empty() {
            return;
        }
        let position = position.min(visible.len() - 1);
        let id = visible[position].id.clone();
        if self.selected.as_ref() != Some(&id) {
            self.detail_scroll = 0;
        }
        self.selected = Some(id);
        self.selected_index = position;
    }

    fn pin_selection(&mut self) {
        if let Some(position) = self.selected_position() {
            self.select(position);
        }
    }

    fn move_by(&mut self, delta: isize) {
        let current = self.selected_position().unwrap_or(0);
        self.select(current.saturating_add_signed(delta));
    }

    fn upsert(&mut self, message: Message) {
        match self.messages.iter().position(|old| old.id == message.id) {
            Some(index) if self.messages[index].version > message.version => return,
            Some(index) => {
                self.messages.remove(index);
            }
            None => {}
        }
        let at = self
            .messages
            .iter()
            .position(|old| old.updated <= message.updated)
            .unwrap_or(self.messages.len());
        self.messages.insert(at, message);
    }

    fn say(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            error: false,
        });
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            error: true,
        });
    }

    pub fn update(&mut self, update: Update) -> Option<Effect> {
        match update {
            Update::Connected(messages) => {
                self.pin_selection();
                self.messages.clear();
                for message in messages {
                    self.upsert(message);
                }
                self.connection = Connection::Live;
            }
            Update::Event(event) => {
                self.pin_selection();
                self.upsert(event.message);
            }
            Update::Disconnected(reason) => self.connection = Connection::Lost(reason),
            Update::Saved { label, message } => {
                self.pin_selection();
                self.upsert(*message);
                self.say(label);
            }
            Update::Rejected {
                label,
                error,
                current,
            } => {
                self.pin_selection();
                let changed = current.is_some();
                if let Some(current) = current {
                    self.upsert(*current);
                }
                if changed {
                    self.warn(format!(
                        "{label}: the message changed meanwhile; check it and try again"
                    ));
                } else {
                    self.warn(format!("{label}: {error}"));
                }
            }
            Update::Review(event) => return self.review_event(event),
            Update::Agents(agents) => {
                if let Mode::Forward(forward) = &mut self.mode {
                    forward.agents = Some(agents);
                    forward.cursor = 0;
                }
            }
        }
        None
    }

    /// The wait the event belongs to, taken out of [`App::reviews`] when `ends`. An event from
    /// a launch the user stopped waiting for, or one replaced by a newer launch, has none.
    fn claim(&mut self, id: &str, token: u64, ends: bool) -> Option<Waiting> {
        let waiting = self.reviews.get(id).filter(|w| w.token == token)?.clone();
        if ends {
            self.reviews.remove(id);
        }
        Some(waiting)
    }

    fn review_event(&mut self, event: ReviewEvent) -> Option<Effect> {
        match event {
            ReviewEvent::Opened {
                id,
                token,
                waits,
                notice,
            } => {
                let waiting = self.claim(&id, token, !waits)?;
                let notice = notice.map(|n| format!(" ({n})")).unwrap_or_default();
                if waits {
                    self.say(format!(
                        "Review open in plannotator-tui; waiting for its decision, r stops waiting{notice}"
                    ));
                    return None;
                }
                let label = format!("Review open in plannotator-tui; marked done{notice}");
                self.finish_by_review(&id, waiting.version, Outcome::Done, label)
            }
            ReviewEvent::Decided {
                id,
                token,
                decision,
                direct,
            } => {
                let waiting = self.claim(&id, token, true)?;
                let outcome = review::outcome(Some(&decision), direct);
                let label = match &outcome {
                    Outcome::Done if direct => "Reviewed; feedback went to the agent, marked done",
                    Outcome::Done => "Approved; marked done",
                    Outcome::ReplyAndDone(_) => "Approved with notes; marked done",
                    Outcome::Reply(_) => "Changes requested; replied, still pending",
                    Outcome::Nothing => {
                        self.say("Review closed without a decision");
                        return None;
                    }
                };
                self.finish_by_review(&id, waiting.version, outcome, label.to_string())
            }
            ReviewEvent::Failed { id, token, error } => {
                self.claim(&id, token, true)?;
                self.warn(format!("Review failed: {error}"));
                None
            }
        }
    }

    /// Applies a review of version `reviewed` of the message. A newer version means the review
    /// no longer covers what is there, so nothing is written.
    fn finish_by_review(
        &mut self,
        id: &str,
        reviewed: u64,
        outcome: Outcome,
        label: String,
    ) -> Option<Effect> {
        let Some(message) = self.message(id) else {
            self.warn(format!("{label}, but {id} is no longer listed"));
            return None;
        };
        if message.version != reviewed {
            let current = message.version;
            self.warn(format!(
                "The message changed after the review opened (v{reviewed}, now v{current}); \
                 nothing recorded, review it again"
            ));
            return None;
        }
        let request = match outcome {
            Outcome::Done => Request::Answer(AnswerRequest {
                if_version: Some(reviewed),
                answers: Vec::new(),
                done: true,
            }),
            Outcome::ReplyAndDone(text) => reply(text, reviewed, true),
            Outcome::Reply(text) => reply(text, reviewed, false),
            Outcome::Nothing => return None,
        };
        Some(Effect::Job(Job {
            id: id.to_string(),
            label,
            request,
        }))
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(Effect::Quit);
        }
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.normal_key(key),
            Mode::Help => None,
            Mode::Choose(choose) => self.choose_key(choose, key),
            Mode::Text { typing, text } => self.text_key(typing, text, key),
            Mode::Forward(forward) => self.forward_key(forward, key),
        }
    }

    fn normal_key(&mut self, key: KeyEvent) -> Option<Effect> {
        if let Some(delta) = movement(key, true) {
            self.move_by(delta);
            return None;
        }
        match key.code {
            KeyCode::Char('q') => return Some(Effect::Quit),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('a') => {
                self.pin_selection();
                self.show_all = !self.show_all;
            }
            KeyCode::Char('g') | KeyCode::Home => self.select(0),
            KeyCode::Char('G') | KeyCode::End => self.select(usize::MAX),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.detail_scroll = self.detail_scroll.saturating_add(10)
            }
            KeyCode::PageUp | KeyCode::Char('b') => {
                self.detail_scroll = self.detail_scroll.saturating_sub(10)
            }
            KeyCode::Esc => self.notice = None,
            KeyCode::Enter => return self.start_answer(),
            KeyCode::Char('r') => return self.review(),
            KeyCode::Char('f') => {
                let message = self.selected()?;
                self.mode = Mode::Forward(Forward {
                    id: message.id.clone(),
                    version: message.version,
                    query: String::new(),
                    agents: None,
                    cursor: 0,
                });
                return Some(Effect::LoadAgents);
            }
            KeyCode::Char('d') => {
                let message = self.open_selected("mark done")?;
                return Some(Effect::Job(Job {
                    id: message.id.clone(),
                    label: "Marked done".into(),
                    request: Request::Answer(AnswerRequest {
                        if_version: Some(message.version),
                        answers: Vec::new(),
                        done: true,
                    }),
                }));
            }
            KeyCode::Char('x') => {
                let message = self.open_selected("dismiss")?;
                return Some(Effect::Job(Job {
                    id: message.id.clone(),
                    label: "Dismissed".into(),
                    request: Request::Patch(PatchRequest {
                        if_version: message.version,
                        ops: vec![
                            Op::SetStatus(Status::Done),
                            Op::SetResolution(Resolution::Dismissed),
                        ],
                    }),
                }));
            }
            _ => {}
        }
        None
    }

    /// The selected message unless it is already done.
    fn open_selected(&mut self, action: &str) -> Option<Message> {
        let message = self.selected()?.clone();
        if message.status == Status::Done {
            self.warn(format!("Cannot {action}: the message is already done"));
            return None;
        }
        Some(message)
    }

    fn start_answer(&mut self) -> Option<Effect> {
        let message = self.selected()?.clone();
        let Some(question) = current_question(&message) else {
            if message.questions.is_empty() {
                self.warn("No question to answer: d marks it done, r reviews it");
            } else {
                self.warn("Every question is answered: d marks it done");
            }
            return None;
        };
        let draft = Draft {
            id: message.id.clone(),
            version: message.version,
            question: question.clone(),
            selected: Vec::new(),
        };
        if question.choices.is_empty() {
            self.mode = Mode::Text {
                typing: Typing::Other(draft),
                text: String::new(),
            };
            return None;
        }
        let cursor = question
            .recommended
            .as_ref()
            .and_then(|recommended| question.choices.iter().position(|c| c == recommended))
            .unwrap_or(0);
        self.mode = Mode::Choose(Choose {
            id: message.id.clone(),
            version: message.version,
            picked: vec![false; question.choices.len()],
            question: question.clone(),
            cursor,
        });
        None
    }

    fn choose_key(&mut self, mut choose: Choose, key: KeyEvent) -> Option<Effect> {
        if let Some(delta) = movement(key, true) {
            choose.cursor = choose
                .cursor
                .saturating_add_signed(delta)
                .min(choose.other_index());
            self.mode = Mode::Choose(choose);
            return None;
        }
        let on_other = choose.cursor == choose.other_index();
        let picked: Vec<String> = choose
            .question
            .choices
            .iter()
            .zip(&choose.picked)
            .filter(|(_, picked)| **picked)
            .map(|(choice, _)| choice.clone())
            .collect();
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Char(' ') if choose.question.multi && !on_other => {
                choose.picked[choose.cursor] = !choose.picked[choose.cursor];
                self.mode = Mode::Choose(choose);
            }
            KeyCode::Enter | KeyCode::Char(' ') if on_other => {
                self.mode = Mode::Text {
                    typing: Typing::Other(Draft {
                        id: choose.id,
                        version: choose.version,
                        question: choose.question,
                        selected: picked,
                    }),
                    text: String::new(),
                };
            }
            KeyCode::Enter => {
                let selected = if choose.question.multi && !picked.is_empty() {
                    picked
                } else {
                    vec![choose.question.choices[choose.cursor].clone()]
                };
                self.mode = Mode::Text {
                    typing: Typing::Note(Draft {
                        id: choose.id,
                        version: choose.version,
                        question: choose.question,
                        selected,
                    }),
                    text: String::new(),
                };
            }
            _ => self.mode = Mode::Choose(choose),
        }
        None
    }

    fn text_key(&mut self, typing: Typing, mut text: String, key: KeyEvent) -> Option<Effect> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return None,
            KeyCode::Enter => {
                let (draft, other, note) = match typing {
                    Typing::Other(draft) => {
                        if text.trim().is_empty() {
                            self.mode = Mode::Text {
                                typing: Typing::Other(draft),
                                text,
                            };
                            return None;
                        }
                        (draft, Some(text), None)
                    }
                    Typing::Note(draft) => {
                        let note = (!text.trim().is_empty()).then_some(text);
                        (draft, None, note)
                    }
                };
                return self.submit_answer(draft, other, note);
            }
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char('u') if control => text.clear(),
            KeyCode::Char('w') if control => delete_word(&mut text),
            KeyCode::Char(c) if !control => text.push(c),
            _ => {}
        }
        self.mode = Mode::Text { typing, text };
        None
    }

    fn submit_answer(
        &mut self,
        draft: Draft,
        other: Option<String>,
        note: Option<String>,
    ) -> Option<Effect> {
        let Some(message) = self.message(&draft.id) else {
            self.warn("The message is no longer listed");
            return None;
        };
        let done = message.questions.iter().all(|question| {
            question.id == draft.question.id
                || message.answers.iter().any(|a| a.question == question.id)
        });
        let answer = Answer {
            question: draft.question.id.clone(),
            selected: draft.selected,
            other,
            note,
        };
        let label = if done {
            "Answered; marked done"
        } else {
            "Answered"
        };
        Some(Effect::Job(Job {
            id: draft.id,
            label: label.into(),
            request: Request::Answer(AnswerRequest {
                if_version: Some(draft.version),
                answers: vec![answer],
                done,
            }),
        }))
    }

    fn forward_key(&mut self, mut forward: Forward, key: KeyEvent) -> Option<Effect> {
        if let Some(delta) = movement(key, false) {
            let last = forward.matches().len().saturating_sub(1);
            forward.cursor = forward.cursor.saturating_add_signed(delta).min(last);
            self.mode = Mode::Forward(forward);
            return None;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return None,
            KeyCode::Enter => {
                let Some(target) = forward.target() else {
                    self.mode = Mode::Forward(forward);
                    return None;
                };
                return Some(Effect::Job(Job {
                    id: forward.id.clone(),
                    label: format!("Forwarded to {target}"),
                    request: Request::Patch(PatchRequest {
                        if_version: forward.version,
                        ops: vec![
                            Op::AddSubscriber(target),
                            Op::SetStatus(Status::Done),
                            Op::SetResolution(Resolution::Forwarded),
                        ],
                    }),
                }));
            }
            KeyCode::Backspace => {
                forward.query.pop();
                forward.cursor = 0;
            }
            KeyCode::Char('u') if control => {
                forward.query.clear();
                forward.cursor = 0;
            }
            KeyCode::Char('w') if control => {
                delete_word(&mut forward.query);
                forward.cursor = 0;
            }
            KeyCode::Char(c) if !control => {
                forward.query.push(c);
                forward.cursor = 0;
            }
            _ => {}
        }
        self.mode = Mode::Forward(forward);
        None
    }

    fn review(&mut self) -> Option<Effect> {
        let message = self.selected()?.clone();
        if let Some(waiting) = self.reviews.remove(&message.id) {
            waiting.cancel.store(true, Ordering::Relaxed);
            self.say("Stopped waiting for the review");
            return None;
        }
        if let Some(Err(err)) = message.review.as_ref().map(ReviewRequest::validate) {
            self.warn(format!("Cannot open the review: {err}"));
            return None;
        }
        if message.review.is_none() && message.body.trim().is_empty() {
            self.warn("Nothing to review: no review request and no body");
            return None;
        }
        self.next_token += 1;
        let waiting = Waiting {
            token: self.next_token,
            version: message.version,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        self.reviews.insert(message.id.clone(), waiting.clone());
        self.say("Opening the review…");
        Some(Effect::Review {
            message: Box::new(message),
            token: waiting.token,
            cancel: waiting.cancel,
        })
    }
}

fn reply(text: String, if_version: u64, finish: bool) -> Request {
    Request::Reply {
        reply: ReplyRequest {
            from: None,
            text: Some(text),
            answers: Vec::new(),
        },
        if_version,
        finish,
    }
}

/// A review launched from the TUI and not yet finished.
#[derive(Debug, Clone)]
struct Waiting {
    /// Tells this launch's events from those of an earlier launch for the same message.
    token: u64,
    /// The version the review shows.
    version: u64,
    cancel: Arc<AtomicBool>,
}

/// The first question without an answer.
pub fn current_question(message: &Message) -> Option<&Question> {
    message.questions.iter().find(|question| {
        !message
            .answers
            .iter()
            .any(|answer| answer.question == question.id)
    })
}

/// A move of the cursor: arrows and ctrl-j/ctrl-k always, j/k only where they are not typed.
fn movement(key: KeyEvent, letters: bool) -> Option<isize> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Down => Some(1),
        KeyCode::Up => Some(-1),
        KeyCode::Char('j') if control || letters => Some(1),
        KeyCode::Char('k') if control || letters => Some(-1),
        _ => None,
    }
}

fn delete_word(text: &mut String) {
    let trimmed = text.trim_end().len();
    text.truncate(trimmed);
    let start = text
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    text.truncate(start);
}
