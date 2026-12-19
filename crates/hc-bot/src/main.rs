mod bot;
mod hc;
mod herdr;
mod template;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::bot::{Bot, Config};
use crate::hc::{Hc, Launch, Listed, Terminal};
use crate::herdr::HerdrApp;

/// How long after its start a bot that hasn't reported a status may still be starting up.
const BOOT_SECS: u64 = 60;
/// How long to wait after starting a bot to see whether it stopped at a prompt of its own.
const BLOCKED_CHECK_SECS: u64 = 10;

#[derive(Parser)]
#[command(
    version,
    about = "Create hc-inbox bots and send them messages, starting them in herdr-core (hc)",
    after_help = "Bots live in ~/.config/hc-inbox/bots/<name>/: SOUL.md, sent as the bot's first prompt, and bot.toml.\n\
                  A folder there that lacks either file is not a bot.\n\
                  A bot runs in an hc terminal labeled hc-bot=<name>, shown in Herdr's hc-bots space in a tab named after\n\
                  its folder. Set HC_INBOX_HC when hc is not on PATH, and HC_INBOX_HERDR_APP when herdr-app is neither\n\
                  on PATH nor next to hc."
)]
struct Args {
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a bot.
    New {
        name: String,
        /// Its instructions (`-` reads stdin). Default: the template's, else a starting point to edit.
        #[arg(long, value_name = "FILE")]
        soul: Option<PathBuf>,
        /// Take the command and instructions from an hc template: a name in ~/.config/herdr-core/templates, or a path.
        #[arg(long, value_name = "TEMPLATE")]
        from_template: Option<String>,
        /// Copy a bot's folder, such as an example: it needs SOUL.md and bot.toml, and everything in it is copied.
        #[arg(
            long,
            value_name = "DIR",
            conflicts_with_all = ["soul", "from_template", "cwd", "env", "command"]
        )]
        from: Option<PathBuf>,
        /// The folder it runs in. Default: the bot's own folder.
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Set an environment variable for it (repeatable).
        #[arg(long, value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// The agent to run, such as `claude --permission-mode auto`.
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// List bots and the terminals they run in.
    List,
    /// Show a bot's settings, instructions and terminal.
    Show { name: String },
    /// Stop a bot and delete its folder.
    Rm { name: String },
    /// Deliver a message, starting the bot first if it isn't running.
    Send {
        name: String,
        /// The message, or `-` to read it from stdin. It is typed as `\[hc-inbox] ` and one line of JSON: JSON stays
        /// JSON, other text becomes a JSON string.
        #[arg(allow_hyphen_values = true)]
        text: String,
    },
    /// Start a bot unless it is running.
    Start { name: String },
    /// Stop a bot.
    Stop { name: String },
}

fn main() {
    if let Err(err) = run(Args::parse()) {
        eprintln!("hc-bot: {err:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let hc = Hc::from_env();
    let json = args.json;
    match args.command {
        Cmd::New {
            name,
            from: Some(from),
            ..
        } => {
            let bot = Bot::new(&name)?;
            bot.copy_from(&from)?;
            report(json, json!({ "name": bot.name, "dir": bot.dir }), || {
                format!("created {} from {}", bot.dir.display(), from.display())
            })
        }
        Cmd::New {
            name,
            soul,
            from_template,
            cwd,
            env,
            command,
            from: None,
        } => new(&name, soul, from_template, cwd, env, command, json),
        Cmd::List => list(&hc, json),
        Cmd::Show { name } => show(&hc, &name, json),
        Cmd::Rm { name } => {
            let (bot, _lock) = bot::open_locked(&name)?;
            let stopped = stop(&hc, &bot)?;
            bot.remove()?;
            report(
                json,
                json!({ "removed": bot.name, "stopped": stopped }),
                || format!("removed {}", bot.dir.display()),
            )
        }
        Cmd::Send { name, text } => {
            let text = match text.as_str() {
                "-" => read_stdin()?.trim_end_matches('\n').to_owned(),
                _ => text,
            };
            let (bot, _lock) = bot::open_locked(&name)?;
            let typed = hc_inbox_proto::terminal::inbox_line(&text);
            let (address, started) = deliver(&hc, &bot, Some(&typed))?;
            report(
                json,
                json!({ "address": address, "started": started }),
                || match started {
                    true => format!("started {} in {address} with the message", bot.name),
                    false => format!("sent to {} in {address}", bot.name),
                },
            )
        }
        Cmd::Start { name } => {
            let (bot, _lock) = bot::open_locked(&name)?;
            let (address, started) = deliver(&hc, &bot, None)?;
            report(
                json,
                json!({ "address": address, "started": started }),
                || match started {
                    true => format!("started {} in {address}", bot.name),
                    false => format!("{} is already running in {address}", bot.name),
                },
            )
        }
        Cmd::Stop { name } => {
            let (bot, _lock) = bot::open_locked(&name)?;
            let stopped = stop(&hc, &bot)?;
            report(json, json!({ "stopped": stopped }), || {
                match stopped.is_empty() {
                    true => format!("{} is not running", bot.name),
                    false => format!("stopped {} in {}", bot.name, stopped.join(", ")),
                }
            })
        }
    }
}

fn report(json: bool, value: serde_json::Value, text: impl FnOnce() -> String) -> Result<()> {
    match json {
        true => println!("{value}"),
        false => println!("{}", text()),
    }
    Ok(())
}

fn read_stdin() -> Result<String> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .context("reading the message from stdin")?;
    Ok(text)
}

fn new(
    name: &str,
    soul: Option<PathBuf>,
    from_template: Option<String>,
    cwd: Option<PathBuf>,
    env: Vec<String>,
    command: Vec<String>,
    json: bool,
) -> Result<()> {
    let bot = Bot::new(name)?;
    let template = from_template.as_deref().map(template::load).transpose()?;
    let command = match (command.is_empty(), &template) {
        (false, _) => command,
        (true, Some(template)) => template.command.clone(),
        (true, None) => {
            bail!("give the bot's command after --, such as: hc-bot new {name} -- claude")
        }
    };
    let soul = match (soul, template) {
        (Some(path), _) if path.as_os_str() == "-" => read_stdin()?,
        (Some(path), _) => {
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
        }
        (None, Some(template)) => template.instructions,
        (None, None) => bot::default_soul(name),
    };
    let cwd = cwd
        .map(|cwd| -> Result<PathBuf> {
            let cwd = bot::expand_home(&cwd)?;
            Ok(std::env::current_dir()?.join(cwd))
        })
        .transpose()?;
    let env = env
        .iter()
        .map(|pair| {
            let (key, value) = pair
                .split_once('=')
                .with_context(|| format!("--env takes KEY=VALUE, got {pair:?}"))?;
            bot::validate_env(key)?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    bot.create(&Config { command, cwd, env }, &soul)?;
    report(json, json!({ "name": bot.name, "dir": bot.dir }), || {
        format!(
            "created {}; edit {} to say what it does",
            bot.dir.display(),
            bot.soul_path().display()
        )
    })
}

fn list(hc: &Hc, json: bool) -> Result<()> {
    let mut rows = Vec::new();
    for bot in Bot::list()? {
        let config = bot.config();
        let terminal = hc.find(&bot.name).map(|found| found.into_iter().next());
        rows.push(json!({
            "name": bot.name,
            "command": config.as_ref().ok().map(|config| &config.command),
            "error": config.as_ref().err().map(|err| format!("{err:#}")),
            "terminal": terminal.as_ref().ok().map(|terminal| terminal.as_ref().map(listed_json)),
            "hc_error": terminal.as_ref().err().map(|err| format!("{err:#}")),
        }));
        if !json {
            let state = match &terminal {
                Ok(Some(terminal)) => describe(terminal),
                Ok(None) => "stopped".into(),
                Err(_) => "unknown".into(),
            };
            let command = match &config {
                Ok(config) => shell_words::join(&config.command),
                Err(err) => format!("invalid bot.toml: {err:#}"),
            };
            println!("{:<25}  {:<16}  {command}", bot.name, state);
        }
    }
    if json {
        println!("{}", serde_json::Value::Array(rows));
    }
    Ok(())
}

fn show(hc: &Hc, name: &str, json: bool) -> Result<()> {
    let bot = Bot::open(name)?;
    let config = bot.config()?;
    let cwd = bot.cwd(&config)?;
    let soul = bot.soul()?;
    let terminal = hc.find(&bot.name)?.into_iter().next();
    if json {
        println!(
            "{}",
            json!({
                "name": bot.name,
                "dir": bot.dir,
                "command": config.command,
                "cwd": cwd,
                "env": config.env,
                "soul": soul,
                "terminal": terminal.as_ref().map(listed_json),
            })
        );
        return Ok(());
    }
    println!("name     {}", bot.name);
    println!("folder   {}", bot.dir.display());
    println!("command  {}", shell_words::join(&config.command));
    println!("cwd      {}", cwd.display());
    for (key, value) in &config.env {
        println!("env      {key}={value}");
    }
    let state = terminal.as_ref().map_or("stopped".into(), describe);
    println!("terminal {state}");
    println!("\n{}", soul.trim_end());
    Ok(())
}

fn listed_json(terminal: &Listed) -> serde_json::Value {
    json!({ "address": terminal.address, "status": terminal.status })
}

fn describe(terminal: &Listed) -> String {
    match &terminal.status {
        Some(status) => format!("{} ({status})", terminal.address),
        None => terminal.address.clone(),
    }
}

/// The address of the bot's terminal, and whether this call started it. A running bot gets `typed` with `hc send`;
/// a new one gets it in its first prompt. The caller holds the bot's lock.
fn deliver(hc: &Hc, bot: &Bot, typed: Option<&str>) -> Result<(String, bool)> {
    let config = bot.config()?;
    if let Some((address, terminal)) = running(hc, bot)? {
        match typed {
            Some(typed) => {
                if let Some(left) = terminal.booting(BOOT_SECS, now_ms()) {
                    hc.wait(&address, left);
                }
                hc.send(&address, typed)?;
            }
            // A send leaves a running bot where it is. A start shows one that isn't in Herdr, such as a bot started
            // before hc-bot showed bots there.
            None if !terminal.in_herdr() => {
                let tab = hc::tab_id(&bot.name, now_ms());
                hc.show(&address, &tab)?;
                HerdrApp::from_env().name_tab(&tab, &tab_name(bot));
            }
            None => {}
        }
        return Ok((address, false));
    }

    let cwd = bot.cwd(&config)?;
    let mut argv = Vec::new();
    if !config.env.is_empty() {
        // hc starts programs with its own environment, not the caller's.
        argv.push("env".to_owned());
        argv.extend(
            config
                .env
                .iter()
                .map(|(key, value)| format!("{key}={value}")),
        );
    }
    argv.extend(config.command.iter().cloned());
    let prompt = bot::first_prompt(&bot.soul()?, typed);
    if !prompt.is_empty() {
        argv.push(prompt);
    }
    let tab = hc::tab_id(&bot.name, now_ms());
    let started = hc.start(&Launch {
        bot: &bot.name,
        cwd: &cwd,
        argv,
        tab: tab.clone(),
    })?;
    warn_if_blocked(hc, bot, &started.address);
    HerdrApp::from_env().name_tab(&tab, &tab_name(bot));
    Ok((started.address, true))
}

/// The base name of the bot's folder.
fn tab_name(bot: &Bot) -> String {
    bot.dir.file_name().map_or_else(
        || bot.name.clone(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The prompt is an argument of the program, so it arrives with it. What can still go wrong is the agent stopping at a
/// prompt of its own, such as whether to trust the folder, which nobody may be watching.
fn warn_if_blocked(hc: &Hc, bot: &Bot, address: &str) {
    hc.wait(address, BLOCKED_CHECK_SECS);
    match hc.get(address) {
        Ok(terminal) => {
            if let Some(why) = terminal.blocked() {
                eprintln!(
                    "hc-bot: warning: {} in {address} is blocked: {why}; see it with: hc attach {address}",
                    bot.name
                );
            }
        }
        Err(err) => eprintln!(
            "hc-bot: warning: cannot check {} in {address}: {err:#}",
            bot.name
        ),
    }
}

/// A terminal left with only a shell loses the label, so the bot starts afresh in a new tab. The shell keeps running,
/// since someone may be using it. One in the bots space is marked stale, so `stop` and `rm` can still close its tab.
fn running(hc: &Hc, bot: &Bot) -> Result<Option<(String, Terminal)>> {
    for listed in hc.find(&bot.name)? {
        let terminal = hc.get(&listed.address)?;
        if terminal.is_bare_shell() {
            match terminal.in_bots_space() {
                true => hc.mark_stale(&listed.address, &bot.name)?,
                false => hc.unlabel(&listed.address)?,
            }
            continue;
        }
        return Ok(Some((listed.address, terminal)));
    }
    Ok(None)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn stop(hc: &Hc, bot: &Bot) -> Result<Vec<String>> {
    let mut stopped = Vec::new();
    for terminal in hc
        .find(&bot.name)?
        .into_iter()
        .chain(hc.find_stale(&bot.name)?)
    {
        hc.kill(&terminal.address)?;
        stopped.push(terminal.address);
    }
    Ok(stopped)
}
