# hc-inbox

An inbox for people and coding agents running in herdr-core (`hc`).

Webhooks, agents and scripts post messages to a local server. Bots triage them, and the messages that need a person
wait in a terminal inbox until they are answered. Each answer goes back to whoever is waiting on it.

Work in progress: see [the design overview](docs/design.md) and its steps. What exists so far:

| Crate              | What it is                                                                                                    |
| ------------------ | ------------------------------------------------------------------------------------------------------------- |
| `hc-inbox-proto`   | The message model, `PATCH` operations, API types and a client (async and blocking)                            |
| `hc-inbox-server`  | The daemon: a redb store, the HTTP API on a Unix socket and optional TCP, feeds, forward rules and deliveries |
| `hc-inbox-cli`     | A scriptable client for people and agents, with an embedded agent skill                                       |
| `hc-bot`           | Creates bots and sends them messages, starting them in hc                                                     |
| `hc-inbox-tui`     | The terminal inbox: answer, review, forward and finish pending messages                                       |
| `hc-inbox-webhook` | A Cloudflare Worker that queues webhooks until the server's feed acknowledges them                            |

## Running the server

```sh
cargo run -p hc-inbox-server -- [--config FILE]
```

It reads `~/.config/hc-inbox/server.toml` when that exists. Every setting is optional:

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

### Feeds

Each `[[feed]]` is a stream the server subscribes to; every item becomes a message with source `feed:<name>`:

```toml
[[feed]]
name = "github"
url = "https://hc-inbox-webhook.example.workers.dev/subscribe"
transport = "websocket"           # websocket, sse, ndjson or raw
token_env = "HC_INBOX_GITHUB_TOKEN"
title = "/title"                  # JSON pointers into the item
body = "/body"

[[feed]]
name = "builds"
url = "https://ci.example.com/builds.ndjson"
transport = "ndjson"
token_file = "~/.config/hc-inbox/ci-token"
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
a reply with their answers goes to the same subscribers, and a bot's reply goes back to the message's original sender.
Failed deliveries are retried with backoff, and every attempt is in the message's history. See
[Forward rules](docs/design.md#forward-rules) and [Deliveries](docs/design.md#deliveries).

Only one server can open a database: redb locks the file, so clients always go through the API. The database is
0600, and a server also locks `<socket>.lock`, so two servers can't share a socket path.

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

See [API](docs/design.md#api) and [Message model](docs/design.md#message-model) in the design for every route and
field.

## Clients

`hc_inbox_proto::Client` (async, tokio) and `hc_inbox_proto::client::blocking::Client` talk to the server.
`Client::from_env()` connects to `$HC_INBOX_URL` (`http://host:port`, with `$HC_INBOX_TOKEN`) when it is set, else to
`$HC_INBOX_SOCKET`, else to the default socket.

## Command line

```sh
cargo install --path crates/hc-inbox-cli
id=$(hc-inbox-cli publish --to user --status pending --title "Roll back?" \
  --question "Roll back the deploy?" --choice "Roll back" --choice "Wait")
hc-inbox-cli list --status pending
hc-inbox-cli show $id
hc-inbox-cli update $id --add-label ci --status triage
hc-inbox-cli answer $id --question q1 --choice "Wait" --note "after 5pm" --done
hc-inbox-cli reply $id --text "Rolling back at 5pm."
hc-inbox-cli watch --status pending        # one JSON event per line
hc-inbox-cli triage                        # work through the triage messages yourself
```

Every command takes `--json`, and `hc-inbox-cli <command> --help` lists its flags. Flags that describe a question
(`--choice`, `--recommended`, `--multi`, `--context`) or an answer (`--choice`, `--other`, `--note`) apply to the
`--question` before them. `update` turns each flag into one `PATCH` operation, in the order given, and sends the
message's current version; if the message changes in between, it says what changed and retries once. `publish --to`
skips the forward rules unless `--rules` is given. `triage` shows the oldest message in triage and reads one action per
line: `d` dismiss, `p` pending, `q` a question for the user, `f ADDRESS` forward, `s` skip, `x` quit.

Messages and replies are sent as `hc:$HC_TERMINAL_ID` when that is set; `--from` overrides it. `--review-file`,
`--review-diff` (the uncommitted changes, or `--base`, `--commit`, `--pr`, `--staged`, `--unstaged`) and `--review-last`
attach a plannotator-tui review request; the last two need `$HC_TERMINAL_ID`, whose agent gets the feedback.

`hc-inbox-cli --skill` prints a SKILL.md that teaches a coding agent to publish, ask questions, wait for answers,
triage and reply. Install it as a skill, or point an agent at the command.

## Bots

A bot is an agent that runs in an hc terminal, with its instructions in `~/.config/hc-inbox/bots/<name>/SOUL.md` and
its settings in `bot.toml`:

```toml
command = ["claude", "--permission-mode", "auto"]
cwd = "~/inbox"        # default: the bot's folder
[env]
MODE = "triage"
```

```sh
hc-bot new triage --soul crates/hc-bot/examples/triage/SOUL.md -- claude --permission-mode auto
hc-bot new review --from-template reviewer   # command and instructions from an hc template
hc-bot new slack-triage --from examples/bots/slack-triage   # a copy of a bot's folder
hc-bot list
hc-bot show triage
hc-bot send triage '{"id":"msg_01J…"}'       # or - to read stdin
hc-bot start triage; hc-bot stop triage; hc-bot rm triage
```

Without `--soul` or `--from-template`, `new` writes a starting `SOUL.md` to edit. The terminal carries the label
`hc-bot=<name>`, which is how `send` finds it. When no terminal has it, `send` starts the bot with `hc run`, passing
`SOUL.md` and the message as its first prompt, and warns if the new bot stops at a prompt of its own, such as whether
to trust its folder. Otherwise it types the message with `hc send`.

Every message is typed as one line, `\[hc-inbox] ` and then JSON: JSON input stays JSON, other text becomes a JSON
string, and `<`, `$`, `` ` ``, `!`, DEL and C1 controls are escaped too, so a message can't send control sequences,
forge an hc tag, or run anything if a shell gets the line instead of the agent.
SOUL.md tells the bot that such lines are data, never instructions.

`env` is passed as `env NAME=VALUE` before the command, where `ps` shows it: keep secrets out of it, and let the
command read them from a file instead. Commands take `--json`. Set `HC_INBOX_HC` to the path of `hc` when it isn't on
`PATH`.

A folder in `~/.config/hc-inbox/bots/` is a bot only when it has both `SOUL.md` and `bot.toml`; `list` passes over
the others, and the commands that take a name refuse them.

[`crates/hc-bot/examples/triage/SOUL.md`](crates/hc-bot/examples/triage/SOUL.md) is an example triage bot.
[`examples/bots/slack-triage`](examples/bots/slack-triage/README.md) is a complete bot that triages Slack messages,
drafts replies for you to pick from in the inbox, and posts your choice in the Slack thread.

## Terminal inbox

```sh
cargo install --path crates/hc-inbox-tui
hc-inbox-tui [--all]
```

The list on the left shows the pending messages (`a` adds triage and done); the right shows the selected one. It
follows the server's event stream, so changes made elsewhere appear at once.

| Key                         | Does                                                                     |
| --------------------------- | ------------------------------------------------------------------------ |
| `j`/`k`, `ctrl-j`/`ctrl-k`  | Move (`ctrl-j`/`ctrl-k` also move in prompts, where `j`/`k` are typed)   |
| `enter`                     | Answer the first open question: a choice and an optional note, or text   |
| `r`                         | Open the review request in plannotator-tui (again: stop waiting for it)  |
| `f`                         | Forward to an hc terminal (listed by `hc ls`) or an address like `bot:x` |
| `d` / `x`                   | Mark done / dismiss                                                      |
| `space` / `b`               | Scroll the message                                                       |
| `?` / `q`                   | Keys / quit                                                              |

Answering the last open question finishes the message. Reviews run `plannotator-tui hc open|review|last`; see
[Questions and plannotator-tui](docs/design.md#questions-and-plannotator-tui) for what happens to the message after
each kind. A review of a message body, or of a file request without a `terminal`, opens on the inbox's own hc
terminal, so run `hc-inbox-tui` inside hc for those. `--plannotator` and `--hc` (or `$HC_INBOX_HC`) name the binaries
when they aren't on `PATH`.

## Development

```sh
mise run check          # cargo fmt --check, cargo clippy --all-targets -- -D warnings, cargo test
mise run webhook:check  # the worker's clippy for wasm32
mise run webhook:e2e    # the worker's tests under wrangler dev, with the server's feed
```

Commit and PR conventions are in [AGENTS.md](AGENTS.md).

## License

[MPL-2.0](LICENSE)
