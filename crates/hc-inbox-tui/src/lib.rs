//! hc-inbox-tui: works through pending messages, following the server's event stream.

pub mod app;
pub mod pretty;
pub mod review;
pub mod route;
pub mod ui;
pub mod worker;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use anyhow::{Context as _, Result};
use hc_inbox_proto::Endpoint;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind,
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;

use crate::app::{App, Effect};
use crate::worker::{Job, Update};

const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct Options {
    /// The servers to follow, by machine (`local` for this one), in the order `--on` named them.
    pub servers: Vec<(String, Endpoint)>,
    pub plannotator: PathBuf,
    pub hc: PathBuf,
    pub hc_bot: PathBuf,
    pub show_all: bool,
}

pub fn run(options: Options) -> Result<()> {
    let (updates, received) = mpsc::channel();
    let mut jobs = HashMap::new();
    for (machine, endpoint) in &options.servers {
        let (queue, queued) = mpsc::channel();
        jobs.insert(machine.clone(), queue);
        {
            let machine = machine.clone();
            let endpoint = endpoint.clone();
            let updates = updates.clone();
            std::thread::spawn(move || worker::follow(machine, endpoint, updates));
        }
        let endpoint = endpoint.clone();
        let (answers, answered) = mpsc::channel();
        std::thread::spawn(move || worker::serve_jobs(endpoint, queued, answers));
        let machine = machine.clone();
        let updates = updates.clone();
        // A job's answer names its machine, so a message it brings in is placed there.
        std::thread::spawn(move || {
            for update in answered {
                let update = Update::On {
                    machine: machine.clone(),
                    update: Box::new(update),
                };
                if updates.send(update).is_err() {
                    return;
                }
            }
        });
    }
    {
        let hc = options.hc.clone();
        let updates = updates.clone();
        std::thread::spawn(move || worker::follow_terminals(&hc, updates));
    }
    let mut terminal = ratatui::init();
    let paste = BracketedPaste::enable();
    let result = event_loop(&mut terminal, &options, &received, &updates, &jobs);
    drop(paste);
    ratatui::restore();
    result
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
    jobs: &HashMap<String, Sender<Job>>,
) -> Result<()> {
    let machines = options.servers.iter().map(|(machine, _)| machine.clone());
    let mut app = App::on(options.show_all, machines.collect());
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
            terminal.draw(|frame| ui::render(frame, &app))?;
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
            Event::Resize(..) => redraw = true,
            _ => {}
        }
    }
}

/// Returns `false` to quit.
fn carry_out(
    effect: Effect,
    app: &mut App,
    options: &Options,
    updates: &Sender<Update>,
    jobs: &HashMap<String, Sender<Job>>,
) -> bool {
    match effect {
        Effect::Quit => return false,
        Effect::CopyPrompt(prompt) => {
            let updates = updates.clone();
            std::thread::spawn(move || {
                let result = worker::copy_prompt(&prompt).map_err(|e| e.to_string());
                let _ = updates.send(Update::Clipboard(result));
            });
        }
        Effect::Job(job) => {
            let unrouted = job.clone();
            let routed = route::route(job, app.machines(), app.home(), |id| {
                app.machine_of(id).to_string()
            });
            let (machine, job) = match routed {
                Ok(routed) => routed,
                Err(error) => {
                    app.update(unrouted.unsent(error));
                    return true;
                }
            };
            let sent = match jobs.get(&machine) {
                Some(queue) => queue.send(job),
                None => Err(mpsc::SendError(job)),
            };
            if let Err(mpsc::SendError(job)) = sent {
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
            match review::prepare(&message, token) {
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
            let machines = app.machines().to_vec();
            let updates = updates.clone();
            std::thread::spawn(move || {
                let own = std::env::var("HC_TERMINAL_ID").ok();
                let agents = worker::agents(&hc, &hc_bot, own.as_deref(), &machines);
                let _ = updates.send(Update::Agents(agents));
            });
        }
    }
    true
}

#[cfg(test)]
mod tests;
