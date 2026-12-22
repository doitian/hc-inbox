//! hc-inbox-tui: works through pending messages, following the server's event stream.

pub mod app;
pub(crate) mod mouse;
pub mod pretty;
pub mod review;
pub mod ui;
pub mod worker;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use anyhow::{Context as _, Result};
use hc_inbox_proto::Endpoint;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind, KeyboardEnhancementFlags, MouseButton, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;

use crate::app::{App, Effect};
use crate::worker::{ClipboardTarget, Job, Update};

const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct Options {
    pub endpoint: Endpoint,
    pub plannotator: PathBuf,
    pub hc: PathBuf,
    pub hc_bot: PathBuf,
    pub show_all: bool,
    pub mouse: bool,
}

pub fn run(options: Options) -> Result<()> {
    let (updates, received) = mpsc::channel();
    let (jobs, queued) = mpsc::channel();
    {
        let endpoint = options.endpoint.clone();
        let updates = updates.clone();
        std::thread::spawn(move || worker::follow(endpoint, updates));
    }
    {
        let endpoint = options.endpoint.clone();
        let updates = updates.clone();
        std::thread::spawn(move || worker::serve_jobs(endpoint, queued, updates));
    }
    {
        let hc = options.hc.clone();
        let updates = updates.clone();
        std::thread::spawn(move || worker::follow_terminals(&hc, updates));
    }
    let mut terminal = ratatui::init();
    let paste = BracketedPaste::enable();
    let mouse = MouseCapture::new(options.mouse);
    let result = event_loop(&mut terminal, &options, &received, &updates, &jobs);
    drop(mouse);
    drop(paste);
    ratatui::restore();
    result
}

struct MouseCapture(bool);

impl MouseCapture {
    fn new(enabled: bool) -> Self {
        if enabled {
            let _ = execute!(std::io::stdout(), EnableMouseCapture);
        }
        Self(enabled)
    }
}

impl Drop for MouseCapture {
    fn drop(&mut self) {
        if self.0 {
            let _ = execute!(std::io::stdout(), DisableMouseCapture);
        }
    }
}

/// Keeps the terminal reporting a paste as one event rather than as the keys it contains, so its
/// newlines cannot send an answer, chat or forward.
struct BracketedPaste;

impl BracketedPaste {
    fn enable() -> Self {
        // Best effort: legacy Windows consoles lack bracketed paste, and refusing to start
        // there would be worse than the paste hazard.
        let _ = execute!(std::io::stdout(), EnableBracketedPaste);
        Self
    }
}

impl Drop for BracketedPaste {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    }
}

/// Shift+Space otherwise produces the same text as Space. Only request key codes in
/// the inbox: editors need the terminal's composed text, not the physical keys.
struct InboxKeys;

impl InboxKeys {
    fn enable() -> Self {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
            | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES;
        let _ = execute!(std::io::stdout(), PushKeyboardEnhancementFlags(flags));
        Self
    }
}

impl Drop for InboxKeys {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    options: &Options,
    received: &Receiver<Update>,
    updates: &Sender<Update>,
    jobs: &Sender<Job>,
) -> Result<()> {
    let mut app = App::new(options.show_all);
    let mut inbox_keys = None;
    let mut redraw = true;
    loop {
        while let Ok(update) = received.try_recv() {
            redraw = true;
            if let Some(effect) = app.update(update)
                && !carry_out(effect, &mut app, options, updates, jobs)
            {
                return Ok(());
            }
        }
        if redraw {
            if app.mode == app::Mode::Normal {
                inbox_keys.get_or_insert_with(InboxKeys::enable);
            } else {
                inbox_keys = None;
            }
            let requests = app.take_title_requests();
            if !requests.is_empty() {
                let hc = options.hc.clone();
                let updates = updates.clone();
                std::thread::spawn(move || {
                    let titles = requests
                        .into_iter()
                        .map(|address| {
                            let title = worker::terminal_title(&hc, &address);
                            (address, title)
                        })
                        .collect();
                    let _ = updates.send(Update::TerminalTitles(titles));
                });
            }
            let frame = terminal.draw(|frame| ui::render(frame, &app))?;
            if let Some(text) = app.take_detail_copy(frame.buffer) {
                copy_to_clipboard(text, ClipboardText::Selection, updates);
            }
            redraw = false;
        }
        if !event::poll(TICK).context("poll terminal events")? {
            continue;
        }
        match event::read().context("read terminal event")? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                redraw = true;
                if let Some(effect) = app.handle_key(key)
                    && !carry_out(effect, &mut app, options, updates, jobs)
                {
                    return Ok(());
                }
            }
            Event::Paste(text) => {
                redraw = true;
                app.handle_paste(&text);
            }
            Event::Mouse(mouse)
                if matches!(
                    mouse.kind,
                    MouseEventKind::Down(MouseButton::Left)
                        | MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown
                ) || (app.detail_mouse.is_some()
                    && matches!(
                        mouse.kind,
                        MouseEventKind::Drag(MouseButton::Left)
                            | MouseEventKind::Up(MouseButton::Left)
                    )) =>
            {
                redraw = true;
                if let Some(effect) = app.handle_mouse(mouse)
                    && !carry_out(effect, &mut app, options, updates, jobs)
                {
                    return Ok(());
                }
            }
            Event::Resize(..) => {
                app.detail_mouse = None;
                redraw = true;
            }
            _ => {}
        }
    }
}

enum ClipboardText {
    Prompt,
    Selection,
}

fn copy_to_clipboard(text: String, kind: ClipboardText, updates: &Sender<Update>) {
    let updates = updates.clone();
    std::thread::spawn(move || {
        let (what, desktop, terminal) = match kind {
            ClipboardText::Prompt => (
                "prompt",
                "Agent prompt copied",
                "Agent prompt sent to terminal clipboard (OSC 52)",
            ),
            ClipboardText::Selection => (
                "selected text",
                "Selected text copied",
                "Selected text sent to terminal clipboard (OSC 52)",
            ),
        };
        let result = worker::copy_text(&text)
            .map(|target| match target {
                ClipboardTarget::Desktop => desktop,
                ClipboardTarget::Terminal => terminal,
            })
            .map_err(|error| format!("Cannot copy {what}: {error}"));
        let _ = updates.send(Update::Clipboard(result));
    });
}

/// Returns `false` to quit.
fn carry_out(
    effect: Effect,
    app: &mut App,
    options: &Options,
    updates: &Sender<Update>,
    jobs: &Sender<Job>,
) -> bool {
    match effect {
        Effect::Quit => return false,
        Effect::CopyPrompt(prompt) => copy_to_clipboard(prompt, ClipboardText::Prompt, updates),
        Effect::Job(job) => {
            if let Err(mpsc::SendError(job)) = jobs.send(job) {
                let error = "the request thread stopped";
                app.connection = app::Connection::Lost(error.into());
                app.update(job.unsent(error.into()));
            }
        }
        Effect::Review {
            message,
            token,
            cancel,
        } => {
            let id = message.id.clone();
            let own = std::env::var("HC_TERMINAL_ID")
                .ok()
                .filter(|terminal| !terminal.is_empty());
            match review::prepare(&message, token, own.as_deref()) {
                Ok(review) => {
                    let program = options.plannotator.clone();
                    let updates = updates.clone();
                    std::thread::spawn(move || {
                        review::run(&program, review, &cancel, |event| {
                            let _ = updates.send(Update::Review(event));
                        });
                    });
                }
                Err(err) => {
                    app.update(Update::Review(review::ReviewEvent::Failed {
                        id,
                        token,
                        error: format!("cannot prepare the review: {err}"),
                    }));
                }
            }
        }
        Effect::LoadAgents => {
            let hc = options.hc.clone();
            let hc_bot = options.hc_bot.clone();
            let updates = updates.clone();
            std::thread::spawn(move || {
                let own = std::env::var("HC_TERMINAL_ID").ok();
                let agents = worker::agents(&hc, &hc_bot, own.as_deref());
                let _ = updates.send(Update::Agents(agents));
            });
        }
    }
    true
}

#[cfg(test)]
mod tests;
