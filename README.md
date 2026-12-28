# hc-inbox

An inbox for people and coding agents running in herdr-core (`hc`).

Webhooks, agents and scripts post messages to a local server. Bots triage them, and the messages that need a person
wait in a terminal inbox until they are answered. Each answer goes back to whoever is waiting on it.

| Crate              | What it is                                                                                                    |
| ------------------ | ------------------------------------------------------------------------------------------------------------- |
| `hc-inbox-server`  | The daemon: a redb store, the HTTP API on a local socket and optional TCP, feeds, forwards and deliveries     |
| `hc-inbox-cli`     | A scriptable client for people and agents, with an embedded agent skill                                       |
| `hc-inbox-tui`     | The terminal inbox: answer, review, forward and finish pending messages; chat with agents                     |
| `hc-bot`           | Creates bots and sends them messages, starting them in hc                                                     |
| `hc-inbox-proto`   | The message model, `PATCH` operations, API types and a client (async and blocking)                            |
| `hc-inbox-webhook` | A Cloudflare Worker that queues webhooks until the server's feed acknowledges them                            |

[The design overview](docs/design.md) describes how they fit together.

## Install

hc-inbox runs on Linux and macOS. It delivers to agents through herdr-core (`hc`), and the terminal inbox opens
reviews in plannotator-tui when it is installed. In the Herdr app, the
[Command Center](https://github.com/doitian/herdr-plugins) mod shows pending messages in its Inbox bar and opens
the terminal inbox.

With [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), which downloads the release binaries:

```sh
cargo binstall hc-inbox-server hc-inbox-cli hc-inbox-tui hc-bot
```

The archives are also on the [releases page](https://github.com/doitian/hc-inbox/releases), one per binary and
target: Linux and macOS on x86_64 and aarch64, and Windows on x86_64. To build from source instead:

```sh
cargo install hc-inbox-server hc-inbox-cli hc-inbox-tui hc-bot
```

## Quick start

Start the server as a service, which also records where `hc` and `hc-bot` are (see [Service](#service)):

```sh
hc-inbox-server service install
```

Ask yourself a question, as an agent or a script would, and answer it in the terminal inbox:

```sh
hc-inbox-cli publish --to user --status pending --title "Roll back?" \
  --question "Roll back the deploy?" --choice "Roll back" --choice "Wait"
hc-inbox-tui
```

Add a bot that triages new messages, and a rule that sends them to it, in `~/.config/hc-inbox/server.toml`:

```sh
hc-bot new triage -- claude --permission-mode auto   # then edit ~/.config/hc-inbox/bots/triage/SOUL.md,
                                                     # or start from crates/hc-bot/examples/triage/SOUL.md
```

```toml
[[forward]]
name = "triage"
match = { status = "new" }
to = "bot:triage"
```

```sh
hc-inbox-server service stop && hc-inbox-server service start   # read the config again
hc-inbox-cli publish --title "Deploy failed on main" --body "The deploy of a1b2c3 failed."
```

The bot gets the message in its hc terminal, and either closes it or makes it pending with questions for you. When you
answer in `hc-inbox-tui`, the answer goes back to the bot. To receive webhooks, deploy
[hc-inbox-webhook](crates/hc-inbox-webhook/README.md) and subscribe to it with a [feed](#feeds).

## Configuration

The server reads `~/.config/hc-inbox/server.toml` (`$XDG_CONFIG_HOME/hc-inbox/server.toml`) when that exists, or the
file given with `--config`. Every setting is optional:

```toml
socket = "/path/to/server.sock"   # default below, or $HC_INBOX_SOCKET
db = "~/.local/state/hc-inbox/inbox.redb"
listen = "127.0.0.1:7317"         # also serve on TCP; needs a token
token_file = "~/.config/hc-inbox/token"
token_env = "HC_INBOX_TOKEN"      # used when token_file is unset
```

The Unix socket is `$XDG_RUNTIME_DIR/hc-inbox/server.sock`, or `~/Library/Caches/hc-inbox/server.sock` on macOS when
`XDG_RUNTIME_DIR` is unset, with mode 0600 and no token. TCP is off unless `listen` is set, and then every request needs
`Authorization: Bearer <token>`. The token comes from a file or the environment, never from the config itself.

On Windows the local socket is the named pipe `\\.\pipe\hc-inbox-<user>`, which only that user, SYSTEM and
Administrators can open; `socket` or `$HC_INBOX_SOCKET` names another as `\\.\pipe\<name>`. The home folder is
`%USERPROFILE%` when `HOME` is unset, and the database defaults to `%LOCALAPPDATA%\hc-inbox\inbox.redb`.

Only one server can open a database: redb locks the file, so clients always go through the API. The database is
0600, and a server also locks `<socket>.lock` (on Windows it holds the pipe's name), so two servers can't share a
socket path. The server reads its config when it starts; restart it after a change.

### Feeds

Each `[[feed]]` is a stream the server subscribes to; every item becomes a message with source `feed:<name>`:

```toml
[[feed]]
name = "github"
url = "https://hc-inbox-webhook.example.workers.dev/subscribe"
transport = "websocket"           # websocket, sse, ndjson or raw
token_file = "~/.config/hc-inbox/github-token"
title = "/title"                  # JSON pointers into the item
body = "/body"
title_lines = "first"             # or "join": what a title of several lines keeps
url_template = "{{ html_url }}"   # minijinja; title_template and body_template too

[[feed]]
name = "builds"
url = "https://ci.example.com/builds.ndjson"
transport = "ndjson"
token_env = "HC_INBOX_BUILDS_TOKEN"
cursor_field = "seq"              # resumes with ?after=<seq>
```

Feeds resume from a checkpoint after a reconnect or a restart, drop items they have already saved, and reconnect with
exponential backoff up to a minute. See [Feeds](docs/design.md#feeds) for every key.

To receive webhooks without exposing the server, deploy
[hc-inbox-webhook](crates/hc-inbox-webhook/README.md) to Cloudflare and subscribe to it with a
`websocket` feed.

### Forward rules and deliveries

Each new message goes through the `[[forward]]` rules in order. The first that matches adds its subscriber and sets the
message's status; with no match it waits for the user, `pending`:

```toml
hc = "/opt/homebrew/bin/hc"            # default: $HC_INBOX_HC, else hc on PATH
hc_bot = "~/.cargo/bin/hc-bot"         # default: hc-bot on PATH
http_secret_file = "~/.config/hc-inbox/http-secret"   # signs http deliveries
http_secret_env = "HC_INBOX_HTTP_SECRET"              # used when http_secret_file is unset

[[forward]]
name = "triage-webhooks"
match = { source = "feed:*", status = "new" }   # also label, sender (a kind) and title (a regex)
to = "bot:triage"
set_status = "triage"                           # the default
```

The server delivers each message to its subscribers other than the user: `hc` addresses with `hc send`, `bot`
addresses with `hc-bot send`, and `http` addresses with a POST signed by HMAC-SHA256. When the user finishes a message,
answered or dismissed, a reply with their answers goes to the message's sender and to the same subscribers, so an agent
that asks a question gets the answer typed into its terminal; a bot's reply reaches the sender too. A notice without
questions or a review request tells its sender nothing when it is marked done.
Failed deliveries are retried with backoff, and every attempt is in the message's history. See
[Forward rules](docs/design.md#forward-rules) and [Deliveries](docs/design.md#deliveries).

### Notifications

Each `[[notify]]` table tells you when messages wait for you, that is when they are `pending`, by running a command
or through [Pushover](https://pushover.net). Once a message has been pending for `notify_after` (15 minutes by
default), you get a notification with the number of messages waiting and the 3 most recent of those no earlier
notification told of. At most one notification, of any method, goes out per `notify_interval` (5 minutes by
default); methods with something to tell take turns:

```toml
notify_after = "15m"
notify_interval = "5m"

[[notify]]
name = "desktop"
command = ["/opt/homebrew/bin/terminal-notifier", "-title", "hc-inbox", "-group", "hc-inbox"]
# terminal-notifier reads the text from stdin; default: {"count", "new", "messages"} as JSON
stdin = "{{ count }} waiting{% for m in messages %}, {{ m.title }}{% endfor %}"

[[notify]]
name = "phone"
match = { label = "urgent" }      # the forward rules' keys, except status
pushover = { token_file = "~/.config/hc-inbox/pushover-token", user_env = "PUSHOVER_USER", priority = 1 }
```

A command runs without a shell, and each of its arguments, and `stdin`, is a minijinja template of `count` (the pending
messages the table matches), `new` (those it tells of for the first time) and `messages` (the newest 3 of those, each
with its `id`, `title`, `body`, `url`, `source`, `labels` and so on). Pushover's application token comes from
`token_file`, else the variable named by `token_env` (default `HC_INBOX_PUSHOVER_TOKEN`), and the user key from
`user_file`, else `user_env` (default `HC_INBOX_PUSHOVER_USER`). Its `message` is the count and the listed titles
unless a `message` template says otherwise, `title` is a template too, its link is the newest message's `url`, and
`sound`, `device` and `priority` (-2 to 1) are passed on. Notifications are best effort: each is tried once and a
failure is logged. Publishers choose a message's title, source and labels, so keep them out of a program's options
and pass them on stdin, as above: terminal-notifier looks for some options anywhere in its arguments. Under the
[service](#service), give a command's absolute path, since the service's `PATH` is
minimal, and use the `*_file` keys, since it doesn't copy secrets from the environment. See
[Notifications](docs/design.md#notifications).

### Retention

Done messages are deleted once they haven't changed for
`purge_after` (30 days by default). The server purges them every `purge_interval` (7 days by default, at most once
a minute), counted from the last purge, which the database keeps across restarts. Messages in any other status are
kept. A publish retried with the idempotency key of a purged message answers 410 instead of publishing it again.

```toml
purge_after = "90d"
purge_interval = "1d"
```

See [Retention](docs/design.md#retention).

### Linear

An optional `[linear]` table lets you triage messages in Linear (`l` in `hc-inbox-tui` or `hc-inbox-cli linear <id>`),
receiving issue state changes back through an `hc-inbox-webhook` channel configured with `verify = "linear"`:

```toml
[linear]
channel = "linear"
team = "ENG"
projects = ["Agent Inbox"]                      # optional projects offered in the TUI picker
labels = ["inbox"]                              # optional
token_file = "~/.config/hc-inbox/linear-api-token"  # or token_env (default LINEAR_API_TOKEN)
```

Tracking creates a Linear issue in Triage (with no project by default, or the project you pick) with the message's
title, body, URL attachment, labels, review documents (`--review-file` or a `git diff` patch for `--review-diff`), and
a comment per question. Publishers that set `notify_on_linear` (`--notify-on-linear`) receive a reply notice with the
`linear` issue details when you track the message. Moving the issue to Done extracts answers from nested comment replies
and review results from document comments; moving it to Canceled dismisses the message. See
[Linear integration](docs/design.md#linear-integration).

### Service

`hc-inbox-server service` runs the server in the background: a launchd agent on macOS, a systemd user unit on Linux,
a Task Scheduler task on Windows.

```sh
hc-inbox-server service install     # write it, record hc and hc-bot, start it; again after moving the binaries
hc-inbox-server service status      # installed? answering? with the message counts
hc-inbox-server service stop
hc-inbox-server service start
hc-inbox-server service log [-f] [-n 50]
hc-inbox-server service uninstall   # the config and the database stay
```

A service doesn't get your shell's `PATH` or environment. So `install` writes where `hc` and `hc-bot` are into the
config as `hc` and `hc_bot` (unless it sets them already; it looks for `hc-bot` on `PATH`, then next to the server),
runs the server with `--config` set to that file, sets `HC_INBOX_SOCKET` to the socket it uses when the config sets
none, and keeps the variables that decide where files are (`HC_SESSION`, `HC_SOCKET` and the `XDG_*` folders) when
they are set. Tokens and secrets are not kept: under the service, use `token_file` and `http_secret_file` rather than
the `*_env` settings. The service runs in your home folder, so `install` refuses relative paths in the config: use
absolute ones or `~/…`. The other `service` commands read the installed config each time: to change `socket`, `stop`, edit
it, then `start`.

| Platform | Service                                                   | Log                                   |
| -------- | --------------------------------------------------------- | ------------------------------------- |
| macOS    | `~/Library/LaunchAgents/com.hc-inbox.server.plist`        | `~/.local/state/hc-inbox/server.log`  |
| Linux    | `~/.config/systemd/user/hc-inbox-server.service`, or the `systemd/user` folder the user manager searches | the journal: `journalctl --user -u hc-inbox-server` |
| Windows  | task `hc-inbox-server-<user>`, a copy in `%LOCALAPPDATA%\hc-inbox\server-task.xml` | `%LOCALAPPDATA%\hc-inbox\server.log` |

It starts at login and restarts after a crash. `stop` keeps it stopped until `start` or the next login. After
upgrading the binaries in place, `stop` and `start` run the new server; `mise run install` in a checkout does all
three. On Windows the task needs no admin rights and runs the server without a window; `stop` asks it to shut down
cleanly.

To run it in the foreground instead:

```sh
hc-inbox-server [--config FILE]
```

## API

HTTP/1.1 and JSON, the same routes on both listeners:

```sh
sock=${XDG_RUNTIME_DIR:-~/Library/Caches}/hc-inbox/server.sock
curl --unix-socket $sock -H 'content-type: application/json' \
  -d '{"title":"Deploy failed","subscribers":[{"kind":"user"}]}' http://localhost/v1/messages
curl --unix-socket $sock 'http://localhost/v1/messages?status=pending'
curl --unix-socket $sock -X PATCH -H 'content-type: application/json' \
  -d '{"if_version":1,"ops":[{"set_status":"pending"}]}' http://localhost/v1/messages/<id>
curl --unix-socket $sock -N 'http://localhost/v1/events?after=0'
```

curl can't open a named pipe, so on Windows set `listen` and call the TCP listener with the token.

See [API](docs/design.md#api) and [Message model](docs/design.md#message-model) in the design for every route and
field.

## Clients

`hc_inbox_proto::Client` (async, tokio) and `hc_inbox_proto::client::blocking::Client` talk to the server.
`Client::from_env()` connects to `$HC_INBOX_URL` (`http://host:port`, with `$HC_INBOX_TOKEN`) when it is set, else to
`$HC_INBOX_SOCKET`, else to the default socket.

## Command line

```sh
id=$(hc-inbox-cli publish --to user --status pending --title "Roll back?" \
  --question "Roll back the deploy?" --choice "Roll back" --choice "Wait")
hc-inbox-cli list --status pending
hc-inbox-cli count --waiting               # pending messages not tracked in Linear (--wait N long-polls)
hc-inbox-cli show $id
hc-inbox-cli update $id --add-label ci --status triage
hc-inbox-cli forward $id --to hc:t7 --note "Check the last deploy."
hc-inbox-cli answer $id --question q1 --choice "Wait" --note "after 5pm" --done   # or: answer $id --dismiss
hc-inbox-cli reply $id --text "Rolling back at 5pm."
hc-inbox-cli linear $id [--project P]      # triage in Linear (--no-project clears; --unlink cancels and unlinks)
hc-inbox-cli watch --status pending        # one JSON event per line (--event, --timeout)
hc-inbox-cli triage                        # work through the triage messages yourself
```

Every command takes `--json`, and `hc-inbox-cli <command> --help` lists its flags. Flags that describe a question
(`--choice`, `--recommended`, `--multi`, `--context`) or an answer (`--choice`, `--other`, `--note`) apply to the
`--question` before them. `update` turns each flag into one `PATCH` operation, in the order given, and sends the
message's current version; if the message changes in between, it says what changed and retries once. `publish --to`
skips the forward rules unless `--rules` is given. `triage` shows the oldest message in triage and reads one action per
line: `d` dismiss, `p` pending, `q` a question for the user, `f ADDRESS [NOTE]` forward, `l [PROJECT]` triage in Linear, `s` skip, `x` quit.
Forwarding leaves the status unchanged and appends the note only to the delivered copy.

Messages and replies are sent as `hc:$HC_TERMINAL_ID` when that is set; `--from` overrides it. `--review-file` and
`--review-diff` (the uncommitted changes, or `--base`, `--commit`, `--pr`, `--staged`, `--unstaged`)
attach a review request whose feedback and approval come back as inbox replies (watch or poll with `hc-inbox-cli`
outside herdr-core).

`hc-inbox-cli --skill` prints a SKILL.md that teaches a coding agent to publish, ask questions, take the answers that
come back, triage and reply. Install it as a skill, or point an agent at the command.

## Bots

A bot is an agent that runs in an hc terminal, with its instructions in `~/.config/hc-inbox/bots/<name>/SOUL.md` and
its settings in `bot.toml`:

```toml
command = ["claude", "--permission-mode", "auto"]
cwd = "~/inbox"        # default: the bot's folder
[env]
MODE = "triage"

[[gopass]]             # optional, repeatable: read env vars from gopass on start/resume
entry = "bots/slack"
password = "SLACK_TOKEN"            # optional: env var name for the first line (password)
[gopass.map]                        # optional: gopass field name -> env var name
signing_secret = "SLACK_SIGNING_SECRET"
```

```sh
hc-bot new triage --soul crates/hc-bot/examples/triage/SOUL.md -- claude --permission-mode auto
hc-bot new review --from-template reviewer   # command and instructions from an hc template
hc-bot new slack-triage --from examples/bots/slack-triage   # a copy of a bot's folder
hc-bot list
hc-bot show triage
hc-bot send triage '{"id":"msg_01J…"}'       # or - to read stdin
hc-bot start triage; hc-bot stop triage; hc-bot rm triage
hc-bot reset triage                          # stop it and start it again in a new session
```

Without `--soul` or `--from-template`, `new` writes a starting `SOUL.md` to edit. The terminal carries the label
`hc-bot=<name>`, which is how `send` finds it. When no terminal has it, `send` starts the bot with `hc run`, passing
`SOUL.md` and the message as its first prompt, and warns if the new bot stops at a prompt of its own, such as whether
to trust its folder. Otherwise it types the message with `hc send`.

A bot that starts again, after `stop`, a crash or its tab closing, resumes its session with only the new message, so
it keeps what it learned. hc-bot names each new session with a UUID it keeps beside the bot's folder, in
`<name>.session`, and passes it to Claude Code as `--session-id`, then `--resume`. It knows the flags of `claude`, `pi`
and `omp` (with a saved id), and for `agy` resumes its latest conversation in the bot's folder with `--continue`, as
agy has no flag to name a new conversation. For another agent, say how in `bot.toml`, with `{session}` for the id; an
empty `resume` starts each run afresh:

```toml
[session]
start = ["--session-id", "{session}"]
resume = ["--resume", "{session}"]
missing = "No conversation found with session ID: {session}"   # optional: what it prints when the session is gone
```

The flags go before the command's own `--`, if it has one. A built-in agent's command that already picks a session,
such as `claude -c` or `pi --session`, keeps doing so; remove the flag to let hc-bot manage it (`reset` refuses such a
bot). `claude -p`, `pi -p`, `omp -p` and `agy -p` take each message as their prompt, so such a bot starts afresh each
time. A resumed bot gets the message typed once it is up, so an agent that `[session]` resumes must be interactive.
One that ends while resuming hasn't seen the message: if it
exited with an error and printed `missing` (with the id for `{session}`), it starts in a new session with the message;
any other end, or a shell left in its place, keeps the session and fails the delivery.

`hc-bot reset` stops the bot and starts it in a new session; edits to `SOUL.md` reach a bot only that way, since a
resumed session already has it.

Bots show up in Herdr as tabs of one space, through the labels `herdr.space=hc-bots` and `herdr.tab=…` on their
terminals, without taking the focus. `hc-bot start` brings an already running bot into that space. Closing a bot's tab
ends the bot; the next message starts it again.

Every message is typed as one line, `\[hc-inbox] ` and then JSON: JSON input stays JSON, other text becomes a JSON
string, and `<`, `$`, `` ` ``, `!`, DEL and C1 controls are escaped too, so a message can't send control sequences,
forge an hc tag, or run anything if a shell gets the line instead of the agent.
SOUL.md tells the bot that such lines are data, never instructions.

`env` (and `[[gopass]]`, which `[env]` overrides) is passed as `env NAME=VALUE` before the command, where `ps` shows it:
keep highly sensitive secrets in a file read by the command when `ps` visibility matters. Only `password` and fields
listed in `map` are exported from each `[[gopass]]` entry. Commands take `--json`. Set `HC_INBOX_HC` to the path of
`hc` when it isn't on `PATH`, and `HC_INBOX_GOPASS` when `gopass` isn't on `PATH`. Bots show in Herdr's `hc-bots`
space, each in a tab named after its folder; hc-bot names them with `herdr-app`, found through `HC_INBOX_HERDR_APP`,
next to `hc`, or on `PATH`.

A folder in `~/.config/hc-inbox/bots/` is a bot only when it has both `SOUL.md` and `bot.toml`; `list` passes over
the others, and the commands that take a name refuse them.

[`crates/hc-bot/examples/triage/SOUL.md`](crates/hc-bot/examples/triage/SOUL.md) is an example triage bot.
[`examples/bots/slack-triage`](examples/bots/slack-triage/README.md) is a complete bot that triages Slack messages,
drafts replies for you to pick from in the inbox, and posts your choice in the Slack thread.
[`examples/bots/bot-creator`](examples/bots/bot-creator/README.md) creates bots: it settles a new bot's name, purpose,
agent, model and effort with you, then writes its `SOUL.md` and a `bot.toml` that resumes its session after a restart.

## Terminal inbox

```sh
hc-inbox-tui [--all] [--no-mouse]
```

The list on the left has three tabs—`Pending` (waiting for you), `Tracking` (open issues tracked in Linear) and `All`
(`--all` starts on `All`; `Tab` / `Shift+Tab` or `a` / `A` switches tabs)—and the right shows the selected message. It
follows the server's event stream, so changes made elsewhere appear at once.
Live terminal details appear indented below the sender or recipient. Use a Nerd Font to see the icons for agents,
terminals, bots, users and webhooks. The footer shows shortcuts for the selection. When a message runs past the
pane, the top border shows the visible rows and the total. If your terminal sends `Shift+Space` as `Space`, use
`b`, `Ctrl+B` or `PageUp` to scroll back.

| Key                        | Does                                                                     |
| -------------------------- | ------------------------------------------------------------------------ |
| `j`/`k`, `ctrl-j`/`ctrl-k` | Move (`ctrl-j`/`ctrl-k` also move in prompts, where `j`/`k` are typed)   |
| `enter`                    | Answer the first open question: a choice and an optional note, or text   |
| `1`–`9` / `o`              | Pick or toggle a numbered choice / open Other, without sending           |
| `r`                        | Open the review request in plannotator-tui                               |
| `f`                        | Forward to an hc terminal (listed by `hc ls`) or an address like `bot:x` |
| `c`                        | Chat with agents or bots picked with `@`                                 |
| `l`                        | Triage in Linear (pick optional project, empty by default) or unlink a tracked issue |
| `v`                        | Start Vim-style selection for batch actions (`v` or `Esc` cancels)       |
| `Ctrl+Y`                   | Copy a prompt for an agent to check the selected message(s)              |
| `p`                        | Switch between the message body and raw payload                         |
| `Tab` / `Shift+Tab`, `a` / `A` | Switch between `Pending`, `Tracking` and `All`                      |
| `d` / `x`                  | Mark done / dismiss; an agent waiting on an answer is told               |
| `Space`, `Ctrl+F`, `PageDown` | Scroll the message down                                               |
| `Shift+Space`, `Ctrl+B`, `PageUp`, `b` | Scroll the message up                                        |
| `PageUp` / `PageDown`      | Scroll a long answer prompt, note or free text in the answer form        |
| `ctrl-PageUp` / `PageDown` | Scroll a long answer prompt while typing in the note or free text        |
| Mouse                      | Click to act, drag over message text to copy, wheel to move/scroll (`--no-mouse` disables capture) |
| `?` / `q`                  | Keys / quit                                                              |

Paste the `Ctrl+Y` prompt into an agent with access to `hc-inbox-cli`. It asks the agent to read the message and
history, then recommend next steps without replying or changing the message. It copies the lookup command, not
the message contents. Over SSH or without a desktop clipboard helper, enable OSC 52 clipboard writes in your terminal.

Choices are numbered in the inbox and `hc-inbox-cli show`. Refer to them by number in a note (`Tab`) or in Other.
Use `j`/`k` or the arrow keys for choices past `9`; `Enter` sends the answer.

**Once a message is done, you can't answer its questions.** For messages with questions, confirm with `y` before
marking done, dismissing, starting a review or finishing with skipped questions. `n` or `Esc` goes back.
To forward any message without closing it, press `f`, choose the recipient with `Enter`, type an optional note,
then press `Enter` again to send.
Answering the last open question without skips finishes immediately. Reviews run `plannotator-tui --gate` in-place
in the inbox's terminal, working both inside Herdr (including peek windows) and in plain terminals; see
[Questions and plannotator-tui](docs/design.md#questions-and-plannotator-tui) for how feedback and approvals are
delivered. `--plannotator` and `--hc` (or `$HC_INBOX_HC`) name the binaries when they aren't on `PATH`.

## Development

```sh
mise run install        # install the binaries from this checkout into ~/.cargo/bin, restarting the running service
mise run check          # cargo fmt --check, cargo clippy --all-targets -- -D warnings, cargo test
mise run server         # the server in the foreground
mise run webhook:check  # the worker's clippy for wasm32
mise run webhook:e2e    # the worker's tests under wrangler dev, with the server's feed
```

Commit and PR conventions are in [AGENTS.md](AGENTS.md).

## License

[MPL-2.0](LICENSE)
