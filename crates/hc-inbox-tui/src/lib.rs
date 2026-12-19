//! hc-inbox-tui: works through pending messages, following the server's event stream.

pub mod app;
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
use ratatui::crossterm::event::{self, Event, KeyEventKind};

use crate::app::{App, Effect};
use crate::worker::{Job, Update};

const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct Options {
    pub endpoint: Endpoint,
    pub plannotator: PathBuf,
    pub hc: PathBuf,
    pub hc_bot: PathBuf,
    pub show_all: bool,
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
    let mut terminal = ratatui::init();
    let result = event_loop(&mut terminal, &options, &received, &updates, &jobs);
    ratatui::restore();
    result
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    options: &Options,
    received: &Receiver<Update>,
    updates: &Sender<Update>,
    jobs: &Sender<Job>,
) -> Result<()> {
    let mut app = App::new(options.show_all);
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
    jobs: &Sender<Job>,
) -> bool {
    match effect {
        Effect::Quit => return false,
        Effect::Job(job) => {
            if let Err(mpsc::SendError(job)) = jobs.send(job) {
                let error = "the request thread stopped";
                app.connection = app::Connection::Lost(error.into());
                if let worker::Request::Send { token, .. } = job.request {
                    app.update(Update::Sent {
                        token,
                        result: Err(worker::SendFailed {
                            error: error.into(),
                            published: None,
                        }),
                    });
                }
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
