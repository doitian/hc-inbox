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
use ratatui::crossterm::event::{self, Event, KeyEventKind};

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
    jobs: &HashMap<String, Sender<Job>>,
) -> Result<()> {
    let machines = options.servers.iter().map(|(machine, _)| machine.clone());
    let mut app = App::on(options.show_all, machines.collect());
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
    jobs: &HashMap<String, Sender<Job>>,
) -> bool {
    match effect {
        Effect::Quit => return false,
        Effect::Job(job) => {
            let token = match &job.request {
                worker::Request::Send { token, .. } => Some(*token),
                _ => None,
            };
            let id = job.id.clone();
            let label = job.label.clone();
            let routed = route::route(job, app.machines(), app.home(), |id| {
                app.machine_of(id).to_string()
            });
            let (machine, job) = match routed {
                Ok(routed) => routed,
                Err(error) => {
                    app.update(match token {
                        Some(token) => Update::Sent {
                            token,
                            result: Err(worker::SendFailed {
                                error,
                                published: None,
                            }),
                        },
                        None => Update::Rejected {
                            id,
                            label,
                            error,
                            current: None,
                        },
                    });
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
