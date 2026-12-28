mod bot;
mod gopass;
mod hc;
mod herdr;
mod template;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::bot::{Bot, Config, GopassEnv};
use crate::gopass::Gopass;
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
                  A bot started again resumes its session: for claude, pi, omp and agy by built-in flags, another agent's\
                  when bot.toml says how in [session]. reset starts it in a new session, which also takes in changes to SOUL.md.\n\
                  A bot runs in an hc terminal labeled hc-bot=<name>, shown in Herdr's hc-bots space in a tab named after\n\
                  its folder. Set HC_INBOX_HC when hc is not on PATH, HC_INBOX_HERDR_APP when herdr-app is neither\n\
                  on PATH nor next to hc, and HC_INBOX_GOPASS when gopass is not on PATH."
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
    /// Start a bot unless it is running, resuming its session.
    Start { name: String },
    /// Stop a bot. It resumes its session when it starts again.
    Stop { name: String },
    /// Stop a bot and start it again in a new session.
    Reset { name: String },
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
        Cmd::Reset { name } => {
            let (bot, _lock) = bot::open_locked(&name)?;
            if let Some(flag) = bot.config()?.session_flag() {
                bail!(
                    "{}'s command picks its own session with {flag}, so it would start in that session again: \
                     remove {flag} from {} for reset to start a new session",
                    bot.name,
                    bot.config_path().display()
                );
            }
            let stopped = stop(&hc, &bot)?;
            bot.forget_session()?;
            let (address, _) = deliver(&hc, &bot, None)?;
            report(
                json,
                json!({ "stopped": stopped, "address": address, "session": bot.session_id()? }),
                || format!("started {} in {address} in a new session", bot.name),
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
    bot.create(
        &Config {
            command,
            cwd,
            env,
            gopass: Vec::new(),
            session: None,
        },
        &soul,
    )?;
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
    let session = bot.session_id()?;
    if json {
        println!(
            "{}",
            json!({
                "name": bot.name,
                "dir": bot.dir,
                "command": config.command,
                "cwd": cwd,
                "env": config.env,
                "gopass": config.gopass,
                "soul": soul,
                "session": session,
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
    for gopass in &config.gopass {
        println!("gopass   {}", describe_gopass(gopass));
    }
    let state = terminal.as_ref().map_or("stopped".into(), describe);
    println!("terminal {state}");
    if let Some(session) = &session {
        println!("session  {session}");
    } else if let Some(flag) = config.session_flag() {
        println!(
            "session  picked by the command's {flag}: remove it from bot.toml to let hc-bot resume the bot's session"
        );
    } else if let Some(flag) = config.print_flag() {
        println!(
            "session  new for each start, since the command's {flag} takes each message as a prompt; without it \
             hc-bot resumes the bot's session"
        );
    }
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

fn describe_gopass(gopass: &GopassEnv) -> String {
    let mut parts = Vec::new();
    if let Some(var) = &gopass.password {
        parts.push(format!("password -> {var}"));
    }
    for (field, var) in &gopass.map {
        parts.push(format!("{field} -> {var}"));
    }
    format!("{} ({})", gopass.entry, parts.join(", "))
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
    let env = resolve_env(&config)?;
    let session = config.session();
    if let (Some(session), Some(id)) = (&session, bot.session_id()?) {
        // The message is typed once the agent is up rather than passed with it, so an agent that ends while
        // resuming has not seen it and it can go to a new session instead.
        let address = launch(
            hc,
            bot,
            &cwd,
            launch_argv(&config, &env, session.resume_args(&id)),
        )?;
        let terminal = check_started(hc, bot, &address).and_then(|terminal| {
            match terminal.booting(BOOT_SECS, now_ms()) {
                Some(left) => {
                    hc.wait(&address, left);
                    hc.get(&address)
                        .inspect_err(|err| {
                            eprintln!(
                                "hc-bot: warning: cannot check {} in {address}: {err:#}",
                                bot.name
                            )
                        })
                        .ok()
                }
                None => Some(terminal),
            }
        });
        let Some(terminal) = terminal else {
            bail!(
                "cannot tell whether {} in {address} resumed session {id}, so the message was not sent; see it with: \
                 hc attach {address}",
                bot.name
            );
        };
        if !terminal.finished() && !terminal.is_bare_shell() {
            if let Some(typed) = typed {
                hc.send(&address, typed)?;
            }
            return Ok((address, true));
        }
        if terminal.is_bare_shell() {
            // Takes the label off the shell, so the next delivery starts the bot rather than typing into it.
            running(hc, bot)?;
        }
        let missing = terminal.failed()
            && session
                .missing(&id)
                .is_some_and(|missing| screen_has(hc, &address, &missing));
        if !missing {
            bail!(
                "{} in {address} ended while resuming session {id}, before it got the message; see it with: \
                 hc read {address}. hc-bot reset {} starts it in a new session",
                bot.name,
                bot.name
            );
        }
        eprintln!(
            "hc-bot: warning: {} has no session {id} any more; starting it in a new session",
            bot.name
        );
        bot.forget_session()?;
        // A shell left in its terminal loses the bot's label before the new start takes it.
        running(hc, bot)?;
    }

    let id = session.as_ref().map(|_| bot::new_session_id());
    let session_args = session
        .zip(id.as_deref())
        .map_or_else(Vec::new, |(session, id)| session.start_args(id));
    let mut argv = launch_argv(&config, &env, session_args);
    let prompt = bot::first_prompt(&bot.soul()?, typed);
    if !prompt.is_empty() {
        argv.push(prompt);
    }
    let address = launch(hc, bot, &cwd, argv)?;
    if let Some(id) = id {
        bot.save_session_id(&id)?;
    }
    check_started(hc, bot, &address);
    Ok((address, true))
}

fn resolve_env(config: &Config) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    if !config.gopass.is_empty() {
        let gopass = Gopass::from_env();
        for spec in &config.gopass {
            env.extend(gopass.read_env(spec)?);
        }
    }
    env.extend(
        config
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    Ok(env)
}

/// The bot's command with its environment and `args` after it.
fn launch_argv(config: &Config, env: &BTreeMap<String, String>, args: Vec<String>) -> Vec<String> {
    let mut argv = Vec::new();
    if !env.is_empty() {
        // hc starts programs with its own environment, not the caller's.
        argv.push("env".to_owned());
        argv.extend(env.iter().map(|(key, value)| format!("{key}={value}")));
    }
    argv.extend(config.command_with(args));
    argv
}

fn screen_has(hc: &Hc, address: &str, text: &str) -> bool {
    match hc.read(address, 200) {
        Ok(screen) => screen.contains(text),
        Err(err) => {
            eprintln!("hc-bot: warning: cannot read {address}: {err:#}");
            false
        }
    }
}

/// Starts the bot in a new tab and names the tab. The address of its terminal.
fn launch(hc: &Hc, bot: &Bot, cwd: &Path, argv: Vec<String>) -> Result<String> {
    let tab = hc::tab_id(&bot.name, now_ms());
    let started = hc.start(&Launch {
        bot: &bot.name,
        cwd,
        argv,
        tab: tab.clone(),
    })?;
    HerdrApp::from_env().name_tab(&tab, &tab_name(bot));
    Ok(started.address)
}

fn tab_name(bot: &Bot) -> String {
    bot.dir.file_name().map_or_else(
        || bot.name.clone(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The bot's terminal, once it has had a moment to start. The prompt is an argument of the program, so it arrives with
/// it. What can still go wrong is the agent stopping at a prompt of its own, such as whether to trust the folder, which
/// nobody may be watching, or exiting, such as when it has no session to resume.
fn check_started(hc: &Hc, bot: &Bot, address: &str) -> Option<Terminal> {
    hc.wait(address, BLOCKED_CHECK_SECS);
    match hc.get(address) {
        Ok(terminal) => {
            if let Some(why) = terminal.blocked() {
                eprintln!(
                    "hc-bot: warning: {} in {address} is blocked: {why}; see it with: hc attach {address}",
                    bot.name
                );
            }
            Some(terminal)
        }
        Err(err) => {
            eprintln!(
                "hc-bot: warning: cannot check {} in {address}: {err:#}",
                bot.name
            );
            None
        }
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
