# hc-inbox

An inbox for people and coding agents running in herdr-core (`hc`).

Webhooks, agents and scripts post messages to a local server. Bots triage them, and the messages that need a person
wait in a terminal inbox until they are answered. Each answer goes back to whoever is waiting on it.

Work in progress: see [the design overview](docs/design.md) and its steps. What exists so far:

| Crate             | What it is                                                                         |
| ----------------- | ---------------------------------------------------------------------------------- |
| `hc-inbox-proto`  | The message model, `PATCH` operations, API types and a client (async and blocking) |
| `hc-inbox-server` | The daemon: a redb store and the HTTP API on a Unix socket and optional TCP        |
| `hc-inbox-cli`    | A scriptable client for people and agents, with an embedded agent skill            |
| `hc-inbox-tui`    | The terminal inbox: answer, review, forward and finish pending messages            |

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

Only one server can open a database: redb locks the file, so clients always go through the API. The database is
0600, and a server also locks `<socket>.lock`, so two servers can't share a socket path.

## API

HTTP/1.1 and JSON, the same routes on both listeners:

```sh
sock=${XDG_RUNTIME_DIR:-~/Library/Caches}/hc-inbox/server.sock
curl --unix-socket $sock -H 'content-type: application/json' \
  -d '{"title":"Deploy failed","recipients":[{"kind":"user"}]}' http://localhost/v1/messages
curl --unix-socket $sock 'http://localhost/v1/messages?status=new'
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
```

Every command takes `--json`, and `hc-inbox-cli <command> --help` lists its flags. Flags that describe a question
(`--choice`, `--recommended`, `--multi`, `--context`) or an answer (`--choice`, `--other`, `--note`) apply to the
`--question` before them. `update` turns each flag into one `PATCH` operation, in the order given, and sends the
message's current version; if the message changes in between, it says what changed and retries once.

Messages and replies are sent as `hc:$HC_TERMINAL_ID` when that is set; `--from` overrides it. `--review-file`,
`--review-diff` (the uncommitted changes, or `--base`, `--commit`, `--pr`, `--staged`, `--unstaged`) and `--review-last`
attach a plannotator-tui review request.

`hc-inbox-cli --skill` prints a SKILL.md that teaches a coding agent to publish, ask questions, wait for answers,
triage and reply. Install it as a skill, or point an agent at the command.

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
each kind. `--plannotator` and `--hc` name the binaries when they aren't on `PATH`.

## Development

```sh
mise run check    # cargo fmt --check, cargo clippy --all-targets -- -D warnings, cargo test
```

Commit and PR conventions are in [AGENTS.md](AGENTS.md).

## License

[MPL-2.0](LICENSE)
