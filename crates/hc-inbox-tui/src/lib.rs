//! hc-inbox-tui: works through pending messages, following the server's event stream.

pub mod app;
pub(crate) mod mouse;
pub mod pretty;
pub mod review;
pub mod ui;
pub mod worker;

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use futures_util::StreamExt as _;
use hc_inbox_proto::Endpoint;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableMouseCapture, Event, EventStream, KeyEventKind, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::{cursor, execute, terminal as term};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::app::{App, Effect};
use crate::worker::{ClipboardTarget, Job, Update};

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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context("start async runtime")?;
    let (updates, mut received) = tokio::sync::mpsc::unbounded_channel();
    let (jobs, queued) = mpsc::channel();
    {
        let endpoint = options.endpoint.clone();
        let updates = updates.clone();
        runtime.spawn(worker::follow_async(endpoint, move |update| {
            updates.send(update).is_ok()
        }));
    }
    {
        let endpoint = options.endpoint.clone();
        let updates = updates.clone();
        std::thread::spawn(move || {
            worker::serve_jobs_with(endpoint, queued, move |update| updates.send(update).is_ok())
        });
    }
    let mut terminal = ratatui::init();
    let paste = BracketedPaste::enable();
    let mouse = MouseCapture::new(options.mouse);
    let result = runtime.block_on(event_loop(
        &mut terminal,
        &options,
        &mut received,
        &updates,
        &jobs,
    ));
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

async fn event_loop(
    terminal: &mut DefaultTerminal,
    options: &Options,
    received: &mut UnboundedReceiver<Update>,
    updates: &UnboundedSender<Update>,
    jobs: &Sender<Job>,
) -> Result<()> {
    let mut app = App::new(options.show_all);
    let mut inbox_keys = None;
    let mut term_events = Some(EventStream::new());
    let mut redraw = true;
    loop {
        while let Ok(update) = received.try_recv() {
            let (effect, changed) = app.update_with_redraw(update);
            redraw |= changed;
            if let Some(effect) = effect
                && !carry_out(
                    effect,
                    terminal,
                    &mut inbox_keys,
                    &mut term_events,
                    &mut app,
                    options,
                    received,
                    updates,
                    jobs,
                )?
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
            if app.take_terminal_refresh(Instant::now()) {
                let hc = options.hc.clone();
                let updates = updates.clone();
                std::thread::spawn(move || {
                    let _ = updates.send(Update::Terminals(worker::list_terminals(&hc)));
                });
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

        let stream = term_events.get_or_insert_with(EventStream::new);
        tokio::select! {
            maybe_update = received.recv() => {
                let Some(update) = maybe_update else {
                    return Ok(());
                };
                let (effect, changed) = app.update_with_redraw(update);
                redraw |= changed;
                if let Some(effect) = effect
                    && !carry_out(
                        effect,
                        terminal,
                        &mut inbox_keys,
                        &mut term_events,
                        &mut app,
                        options,
                        received,
                        updates,
                        jobs,
                    )?
                {
                    return Ok(());
                }
            }
            maybe_event = stream.next() => {
                let event = match maybe_event {
                    Some(Ok(event)) => event,
                    Some(Err(err)) => return Err(err).context("read terminal event"),
                    None => return Ok(()),
                };
                match event {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        redraw = true;
                        if let Some(effect) = app.handle_key(key)
                            && !carry_out(
                                effect,
                                terminal,
                                &mut inbox_keys,
                                &mut term_events,
                                &mut app,
                                options,
                                received,
                                updates,
                                jobs,
                            )?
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
                            && !carry_out(
                                effect,
                                terminal,
                                &mut inbox_keys,
                                &mut term_events,
                                &mut app,
                                options,
                                received,
                                updates,
                                jobs,
                            )?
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
    }
}

enum ClipboardText {
    Prompt,
    Selection,
}

fn copy_to_clipboard(text: String, kind: ClipboardText, updates: &UnboundedSender<Update>) {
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

fn suspend_terminal(mouse: bool, inbox_keys: &mut Option<InboxKeys>) {
    *inbox_keys = None;
    if mouse {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    let _ = execute!(std::io::stdout(), cursor::Show);
    let _ = std::io::stdout().flush();
}

fn resume_terminal(terminal: &mut DefaultTerminal, mouse: bool) -> Result<()> {
    term::enable_raw_mode().context("enable raw mode after review")?;
    execute!(
        std::io::stdout(),
        term::EnterAlternateScreen,
        cursor::Hide,
        DisableFocusChange,
        EnableBracketedPaste,
    )
    .context("restore screen after review")?;
    if mouse {
        let _ = execute!(std::io::stdout(), EnableMouseCapture);
    }
    while event::poll(Duration::ZERO).unwrap_or(false) {
        let _ = event::read();
    }
    terminal.clear().context("clear terminal after review")?;
    Ok(())
}

/// Returns `Ok(false)` to quit.
#[allow(clippy::too_many_arguments)]
fn carry_out(
    effect: Effect,
    terminal: &mut DefaultTerminal,
    inbox_keys: &mut Option<InboxKeys>,
    term_events: &mut Option<EventStream>,
    app: &mut App,
    options: &Options,
    received: &mut UnboundedReceiver<Update>,
    updates: &UnboundedSender<Update>,
    jobs: &Sender<Job>,
) -> Result<bool> {
    let mut queue = vec![effect];
    while let Some(effect) = queue.pop() {
        match effect {
            Effect::Quit => return Ok(false),
            Effect::CopyPrompt(prompt) => copy_to_clipboard(prompt, ClipboardText::Prompt, updates),
            Effect::Job(job) => {
                if let Err(mpsc::SendError(job)) = jobs.send(job) {
                    let error = "the request thread stopped";
                    app.connection = app::Connection::Lost(error.into());
                    app.update(job.unsent(error.into()));
                }
            }
            Effect::Review(message) => {
                let id = message.id.clone();
                match review::prepare(&message, Some(&options.hc)) {
                    Ok(prepared) => {
                        *term_events = None;
                        suspend_terminal(options.mouse, inbox_keys);
                        let event =
                            worker::run_review(&options.endpoint, &options.plannotator, prepared);
                        let resumed = resume_terminal(terminal, options.mouse);
                        *term_events = Some(EventStream::new());
                        app.detail_mouse = None;
                        resumed?;
                        while let Ok(update) = received.try_recv() {
                            if let Some(next) = app.update(update) {
                                queue.push(next);
                            }
                        }
                        if let Some(next) = app.update(Update::Review(event)) {
                            queue.push(next);
                        }
                    }
                    Err(err) => {
                        if let Some(next) =
                            app.update(Update::Review(review::ReviewEvent::Failed {
                                id,
                                error: format!("cannot prepare the review: {err}"),
                                conflict: None,
                                saved: None,
                            }))
                        {
                            queue.push(next);
                        }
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
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
