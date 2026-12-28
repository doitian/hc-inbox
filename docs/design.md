# hc-inbox design overview

hc-inbox is a local inbox shared by people and the coding agents they run in herdr-core (`hc`). Messages arrive from
webhooks, agents and scripts. Bots triage them. The ones that need a person wait in a terminal inbox until they are
answered, and each answer goes back to whoever is waiting on it.

```
 webhook ─▶ hc-inbox-webhook (Cloudflare Worker) ═WebSocket═▶ ┐
 other SSE / NDJSON / WebSocket feeds ═══════════════════════▶ │
 hc-inbox-cli publish, agents, scripts ─────── API ──────────▶ hc-inbox-server ──▶ redb
                                                               │   │
                                    forward rules ─────────────┘   └── API + event stream ──▶ hc-inbox-tui, hc-inbox-cli
                                          ▼
                                hc-bot send ─▶ bot agent in hc ─▶ hc-inbox-cli update (pending, questions)
                                                               ◀── reply delivery ── answered and done
```

## Components

| Crate / folder      | Kind                                 | Role                                                                      |
| ------------------- | ------------------------------------ | ------------------------------------------------------------------------- |
| `hc-inbox-proto`    | library                              | Message model, API types and a blocking/async client                      |
| `hc-inbox-server`   | daemon                               | Owns the database. Serves the API, runs feeds, forwards, delivers replies, purges old done messages |
| `hc-inbox-cli`      | binary                               | Scriptable API wrapper for people and agents; `--skill`                   |
| `hc-inbox-tui`      | binary                               | Works through pending messages                                            |
| `hc-bot`            | binary                               | Creates bots and sends them messages, starting them in hc                 |
| `hc-inbox-webhook`  | Cloudflare Worker (Rust, workers-rs) | Turns webhook POSTs into a stream the server subscribes to                |

Everything is Rust, edition 2024, in one Cargo workspace. The worker builds with `worker-build` to Wasm and is
excluded from the default workspace build so `cargo test` stays native.

## Storage and access

The server stores messages in **redb**, as agent-berth does. redb takes an exclusive lock on its file: a second process
that opens the database while the server holds it fails with "Database already open. Cannot acquire lock" (checked on
redb 4.3). So clients never read the file. Every client goes through the server's API, and the server pushes changes
to them, which the TUI needs anyway.

Tables: `messages` (id → core message JSON, without `payload` and `history`), `message_payloads` (id → raw JSON
payload text, written once on publish), `message_history` ((id, event seq) → history entry JSON, append-only per
change and indexing each message's events), `by_status` ((status, updated, id), iterated in reverse for `O(limit)`
lists and updated only when a message's status or update time changes), `events` (seq → event JSON without inline
payloads, hydrated from `message_payloads` when requested), `purged_events` ((at, seq) → index of `purged` tombstone
events for retention pruning), `idempotency` (publish key → message id), `feeds` (feed name → checkpoint),
`feed_items` ((feed name, item id) → message id, for replay protection), `deliveries` (sequence number → delivery
metadata waiting to reach one address, for retries), `delivery_bodies` (sequence number → exact JSON body to deliver),
`deliveries_by_target` ((address, seq) → index to find each target's oldest queued delivery without reading bodies),
`linear_tickets` (message id → tracked Linear ticket and comment/document ids), `linear_by_issue` (Linear issue id →
message id), `meta` (schema version, the last event's sequence number once a [purge](#retention) removed events, and
when the last purge ran). A change writes the core message, its `by_status` entry (when its key changed), its
`message_history` entries and its events in one transaction; a feed item also writes its item id and the feed's
checkpoint in that transaction, and Linear completion updates the ticket, message, history, events and replies in one
transaction. Opening an already-initialized database checks `meta` and loads counts in a read transaction. The server
refuses to open a database with a schema version other than its own; until the first release an older one is not
migrated, and the error says to move it aside.

## API

**HTTP/1.1 + JSON**, served by axum on two listeners with the same routes:

- **Unix socket** (default, `$XDG_RUNTIME_DIR/hc-inbox/server.sock` or `~/Library/Caches/hc-inbox/server.sock`,
  mode 0600; `$HC_INBOX_SOCKET` overrides it). No token: the file permission is the access check.
- **Named pipe** in place of the Unix socket on Windows (default `\\.\pipe\hc-inbox-%USERNAME%`, as hc and agent-berth
  use one there; `$HC_INBOX_SOCKET` or `socket` names another as `\\.\pipe\<name>`). No token: the pipe's access list
  admits only the user, SYSTEM and Administrators, and no remote client. Pipe names are shared by every user of the
  machine, so a client refuses a pipe that a process of another user serves.
- **TCP** (optional, off by default, `listen = "127.0.0.1:7317"`), bearer token required.

HTTP rather than agent-berth's line JSON so the same API works over TCP, from `curl --unix-socket`, and for the event
stream.

On Windows, where `HOME` is usually unset, the home folder is `%USERPROFILE%`, and the database's folder defaults to
`%LOCALAPPDATA%\hc-inbox` instead of `~/.local/state/hc-inbox`. The config stays in `~/.config/hc-inbox`, where hc-bot
already keeps its bots.

| Method and path                  | Effect                                                                 |
| -------------------------------- | ---------------------------------------------------------------------- |
| `POST /v1/messages`              | Publish. Returns the message. An `idempotency_key` makes retries safe. |
| `GET /v1/messages?status=&subscriber=&source=&limit=&omit_payload=` | List                              |
| `GET /v1/messages/{id}`          | One message with its history                                           |
| `PATCH /v1/messages/{id}`        | Update (below). Requires `if_version`; a stale version gets 409.       |
| `POST /v1/messages/{id}/answers` | Answer questions, optionally finishing the message, or dismiss it      |
| `POST /v1/messages/{id}/replies` | Add a reply to the thread, delivered to the sender and the subscribers |
| `POST /v1/messages/{id}/linear`  | Triage in Linear (creates or reuses the issue in Triage with optional `project`, starts watching) |
| `DELETE /v1/messages/{id}/linear?if_version=` | Unlink from Linear (stops watching and marks the issue Canceled) |
| `GET /v1/events?after=<seq>&status=&subscriber=&source=&message=&events=&omit_payload=` | Server-Sent Events: changes and purges, resumable by sequence number |
| `GET /v1/health[?after=&status=&waiting=&if_count=&timeout=]` | Version, counts (with optional long-poll), and Linear availability and configured projects |

Errors are `{"error": "…"}` with 400 (malformed body or query), 401 (TCP token), 404, 409, 410, 415 (no JSON content type), 422
(invalid values) or 502 (Linear API failure). A publish body with a key it doesn't know, or a list, event stream or health request with an unknown query parameter, is malformed
(400) rather than having the key dropped, so an obsolete or misspelled filter or `subscribers` field never silently widens a query or sends a message through the
forward rules instead. A 409 also carries `current`, the message as it is now, so a client can show what changed and
retry. A publish that creates a message answers 201; a retry with a known `idempotency_key` answers 200 with the message
the first one created, or 410 once that message has been [purged](#retention). Lists (most recently updated first, `limit` 100 by default) and events carry messages without
their history; `omit_payload=true` on `/v1/messages` or `/v1/events` also clears `payload` on each message.

`GET /v1/health` returns `counts = {new, triage, pending, waiting, done}`, kept in memory by the store: `waiting` is
the number of `pending` messages not actively tracked in Linear (`!linear.linked`). With `after=<seq>`, the request
waits until `last_seq > after`; with `if_count=<n>` paired with `status=<s>` or `waiting=true`, it waits until that
count differs from `n`. Either long-poll waits up to `timeout` seconds (default 300, max 600) or until server shutdown,
then answers 200 with the current `Health`.

Each stream event carries `seq`, live `counts`, and a tagged body (`kind` is `"message"` or `"purged"`):

- Message change (`event: <change.event>`, such as `created` or `updated`):
  `{"seq": n, "counts": {…}, "kind": "message", "previous_status": "…", "change": <history entry>, "message": …}`
  (`previous_status` is included when the change moved the message from another status).
- Retention purge (`event: purged`):
  `{"seq": n, "counts": {…}, "kind": "purged", "at": "…", "ids": ["msg_…"]}`.

`after=0` replays everything, a missing `after` (and no `Last-Event-ID`)
sends only new events; `Last-Event-ID` takes precedence over `after`, since a reconnecting client resends both.
`events` filters by comma-separated event names (`created`, `updated`, `forwarded`, `answered`, `replied`, `linear`,
`delivered`, `purged`); `status`, `subscriber`, `source` and `message` filter on the message after the change (a
`purged` event matches when `status`, `subscriber` and `source` are unset and `message` is unset or in `ids`). Over
TCP, `/v1/events` sends an SSE keep-alive comment every 60 seconds; local Unix-socket and named-pipe streams send none
because the kernel signals peer disconnect directly. On
shutdown the streams end, and connections still open after a few seconds (a client that stopped reading) are closed.
`payload` is kept as the exact JSON text it arrived as, so large numbers keep every digit. Events send it with the
whitespace between tokens removed, so each event is a single SSE `data` line; clients accept CR, LF and CRLF line
endings as SSE allows. The stream reads from the `events` table, so a reconnect with the last `seq` misses nothing;
 stored events written before `kind` and `counts` were added deserialize as `message` events with default counts.

## Message model

```jsonc
{
  "id": "msg_01J…",               // ULID
  "version": 7,                   // bumped on every change; delivery records don't change it
  "status": "pending",            // new | triage | pending | done
  "source": "feed:github",         // where it came in: feed:<name>, cli, tui, bot:<name>, api
  "sender": { "kind": "hc", "address": "t12", "name": "fix-login" },
  "subscribers": [{ "kind": "bot", "address": "triage" }, { "kind": "user" }],
  "title": "Deploy failed on main",
  "body": "markdown",
  "url": "https://github.com/…/actions/runs/1",  // optional link to what it is about
  "payload": { /* the raw feed event, untouched */ },
  "labels": ["ci"],
  "questions": [{
    "id": "q1",
    "prompt": "Roll back?",
    "context": "markdown",
    "choices": ["Roll back", "Wait"],
    "recommended": "Roll back",
    "multi": false
  }],
  "answers": [{ "question": "q1", "selected": ["Roll back"], "other": null, "note": "after 5pm" }],
  "review": { "kind": "diff", "repo": "/path/to/repo", "base": "main" },  // optional, see below
  "linear": { "id": "…", "identifier": "ENG-123", "url": "https://linear.app/…", "linked": true }, // optional
  "notify_on_linear": true,       // optional (default false): notify sender and subscribers when tracked in Linear
  "resolution": null,             // done: answered | dismissed (older messages may have forwarded)
  "history": [ /* events: created, updated, forwarded, answered, replied, linear, delivered */ ],
  "created": "…", "updated": "…"
}
```

**Addresses.** A sender or subscriber is `{kind, address, name?}`. `kind` is one of:

- `hc`: a terminal (`t12`, `machine/t12`). Delivered with `hc send`.
- `bot`: an hc-bot by name. Delivered with `hc-bot send`, which starts the bot if needed.
- `http`: a URL. Delivered with a signed POST.
- `user`: the person. Delivered by being pending in the TUI.

**Statuses.**

```
new ──forward rule──▶ triage ──bot: needs the user──▶ pending ──user answers──▶ done
 │                      └──bot: nothing to do──────────────────────────────────▶ done (dismissed)
 └──no rule matches──▶ pending ──user dismisses────────────────────────────────▶ done (dismissed)
```

**Updates.** `PATCH` takes a list of operations, applied together or not at all, so a bot can do the whole hand-off in
one call:

```json
{ "if_version": 3, "ops": [
  { "add_subscriber": { "kind": "bot", "address": "triage" } },
  { "add_question": { "prompt": "Reply now?", "choices": ["Yes", "Draft only"] } },
  { "set_status": "pending" },
  { "set_title": "…" }, { "set_body": "…" }, { "add_label": "ci" }
] }
```

The operations: `add_subscriber`, `remove_subscriber`, `add_question` (its `id` defaults to the next free `qN`),
`remove_question`, `set_status`, `set_resolution` (`answered` or `dismissed`; needs status `done`), `set_title`,
`set_body`, `add_label`, `remove_label`, `set_review` (`null` removes it), `set_notify_on_linear` and `forward`. Setting any status other than
`done` clears the resolution. Operations that change nothing record nothing unless they send a forward. A reply
(`POST /replies`) is kept in the history as a `replied` entry.

Adding a subscriber doesn't deliver to it, so a bot can add itself to hear the answer. A `PATCH` can include one
`{"forward":{"to":[{"kind":"hc","address":"t7"}],"note":"Take a look at CI."}}` operation. It adds its recipients as
subscribers and sends the message as the patch leaves it to every listed recipient still subscribed, even one that
already was. Forwarding works in any status and changes neither status nor resolution. A nonblank `note` is appended
to the delivered copy's body, not the original body, and is recorded with the operation in history. The old patch that
sets resolution `forwarded` is rejected; use `forward` instead.

**Answers.** `POST /answers` is what the user decides about a message: `{"if_version": 3, "answers": [ … ], "done":
true}`. Answers replace earlier answers to the same questions. `done` finishes the message as `done`, resolution
`answered`; `"dismiss": true` finishes it as `dismissed` instead, for a message the user won't answer, and is what the
TUI's `x` sends. `if_version` is optional. The history keeps it as an `answered` entry with the answers it gave,
`done`, and `dismissed` when it dismissed. A `PATCH` can also close a message (a triage bot dismisses one that way), but
it names nobody who closed it and sends no reply.

**The sender hears the answer.** An agent that asks the user something shouldn't have to subscribe to its own message
or keep a command running to learn the answer: the message's `sender` is part of its thread. When the user finishes a
message, answered or dismissed, the server builds a reply and delivers it to the sender and to every subscriber
except the user:

```json
{ "in_reply_to": "msg_01J…", "from": { "kind": "user" }, "original_sender": { "kind": "hc", "address": "t12" },
  "resolution": "answered", "answers": [ … ], "reply_to": "hc-inbox-cli reply msg_01J… --text …" }
```

`answers` holds all of the message's answers, so one reply carries the whole decision, sent once: answers that leave
the message open send nothing. `resolution` says how the reply finished the message, `answered` or `dismissed`; a
reply that leaves it open (`POST /replies`) has none and carries `text`. A dismissal carries no `answers`, also when
the user answered some questions before dismissing: those stay on the message, but the user chose none of them in the
end, and a receiver that acts on `answers` alone, as a bot written before dismissals were sent does, must find nothing
to act on. So the whole exchange of an agent with the
user is: publish the questions `--to user`, from an address the server can deliver to (the CLI's default,
`hc:$HC_TERMINAL_ID`); end the turn or keep working; receive the reply as an inbox line. `hc-inbox-cli watch` on the
message still works for a publisher without an address (such as a script) and for one that must block; an agent
that watches is also sent the reply.

Every reply goes to the sender and every subscriber, except the user and whoever wrote it, so no one is sent their own
reply and an address that is both is sent it once. A bot that added itself as a subscriber learns the answer and who
first wrote, and can continue the conversation: it replies through the server (`POST /replies`), and that reaches the
sender too.

The sender is left out of one kind of reply, the one that tells it nothing: a reply without text or answers that
finishes a message it isn't waiting on. A sender waits on a message that has questions or a review request. So a
notice the user marks done or dismisses sends its sender nothing, since a line would only wake an agent to no
purpose, while a question closed without an answer, a review approved without notes and a dismissed review
request each send a reply with only the `resolution`. Subscribers asked to hear of the message, and are sent every
reply.

What the sender isn't told: a forward. The user forwarding a question to another agent (`f`) is a `PATCH`, and the
agent it went to gets the message with its `sender` and answers with a reply, which reaches the sender. Deliveries
are retried with backoff and recorded in the message history (see [Deliveries](#deliveries)); one to a terminal that
no longer exists fails for good and stays in the history.

## Questions and plannotator-tui

The question and answer shapes follow Plannotator Inbox's `:::question` blocks: prompt, context, choices,
recommended, multi-select, a free-text "other", and a note on each choice. An agent that already writes those blocks
can post the same content.

A message can carry a **review request**, which `hc-inbox-tui` opens in-place in its own terminal by suspending its
screen and running `plannotator-tui` with `--gate`, then restoring the inbox screen when `plannotator-tui` exits. Running
in the same terminal keeps keyboard focus when `hc-inbox-tui` runs inside a Herdr peek window and works in any terminal,
with or without Herdr or `hc`:

| `kind`  | Fields                                                     | The TUI runs                                              |
| ------- | ---------------------------------------------------------- | --------------------------------------------------------- |
| `file`  | `path` (a file or folder)                                  | `plannotator-tui <path> --gate --json --result-file <tmp>` |
| `diff`  | `repo` (or legacy `terminal`), one of `base`, `commit`, `pr`, `staged`, `unstaged`, `uncommitted` | `plannotator-tui review <scope> --gate <repo>`; no scope for `uncommitted` |

`diff` requires `repo` (or a legacy `terminal`, resolved with `hc get` when `repo` is absent), and the server refuses
a request with neither (422, at publish and in `set_review`). Agents that want a summary or walkthrough reviewed prepare
a Markdown file and use `file`.

Because `plannotator-tui` draws its UI on `stdout` and requires `stdout` to be a terminal, `hc-inbox-tui` leaves `stdin`
and `stdout` attached to the terminal, clears ambient agent-delivery variables (`HERDR_*`, `HC_TERMINAL_ID`, `REX_*`,
`PLANNOTATOR_TUI_*`) so `plannotator-tui` never sends directly to another pane or opens an agent picker, and captures
each review's output itself:

- For `file` (and body/payload) reviews, `plannotator-tui` writes `{"decision": "approved" | "annotated" | "dismissed",
  "feedback": …}` to `--result-file` when the review ends.
- For `diff` reviews (`review --gate`, which has no `--result-file`), `hc-inbox-tui` sets `PLANNOTATOR_TUI_DELIVER_CMD`
  to a helper script in a private temporary folder prepended to `PATH`. Pressing `Send` (`E`) in `plannotator-tui` pipes
  the diff annotations to the helper while keeping the diff open; pressing `Approve` (`A`) pipes the approval (with any
  unsent notes) and closes `plannotator-tui`.

`hc-inbox-tui` sends every review outcome through `hc-inbox-server` as the user's replies and answer: approved → `done`
(`answered`), with any notes sent first as a reply (`POST /replies` then `POST /answers`); changes requested (`annotated`
or `Send`) → a reply with the annotations, and the message stays `pending`; closed without a decision (`dismissed` / `q`)
→ nothing sent, and the message stays `pending`. Both replies reach the message's `sender` and `subscribers`.

An agent attaches a request when it publishes: `hc-inbox-cli publish --review-file plan.md` or
`--review-diff [--base main | --commit SHA | --pr N | --staged | --unstaged]`. `--review-diff` records the current
folder as `repo` and needs no `$HC_TERMINAL_ID`: an agent outside herdr-core (without an `hc` sender address for push
delivery) can publish either kind of review and read the replies and resolution with `hc-inbox-cli watch` or by polling
`hc-inbox-cli show`. A bare `--review-diff` asks for the `uncommitted` scope, what `plannotator-tui` reviews when given
none. A message with no request opens as a `file` review of its body and payload: a markdown file of the title on one
line, a `Payload` section and then the body (under `Body` when a payload comes first), with the payload and a body that
is a JSON object or array each pretty-printed in a `json` code block. The body comes last, so Markdown it leaves open,
such as a code fence the end of the file closes, can't take in the payload.

A review records its outcome only against the version of the message it showed (advancing across replies sent within the
same diff review session): when another change has arrived meanwhile, the TUI refuses to overwrite it and asks for the
review to be done again.

## Feeds

The server subscribes to feeds listed in its config. Each feed has a name, a URL, a transport and optional auth:

| Transport   | Framing                                | Resume                                        |
| ----------- | -------------------------------------- | --------------------------------------------- |
| `websocket` | one JSON or text frame per message     | the hc-inbox-webhook ack protocol (below), or none |
| `sse`       | `data:` lines; `id:` is the checkpoint | `Last-Event-ID`                              |
| `ndjson`    | one JSON object per line               | `?after=<checkpoint>` if `cursor_field` is set |
| `raw`       | each chunk, or each line, is a message | none                                          |

Each item becomes a message with `source = feed:<name>`, the item in `payload`, and title, body and URL taken from
configurable JSON pointers or templates (default: the whole item, on one line for the title and pretty-printed for the
body; no URL). Reconnects back off exponentially up to a
minute; the server saves each item before it advances the checkpoint, and drops replays by the feed's item id.

The keys of a `[[feed]]` table:

| Key                       | Meaning                                                                                         |
| ------------------------- | ----------------------------------------------------------------------------------------------- |
| `name`, `url`, `transport` | Required. A websocket `url` may be `http(s)://`, which becomes `ws(s)://`                      |
| `token_file`, `token_env` | The bearer token, from a file or an environment variable (the file wins); none when both unset |
| `title`, `body`           | JSON pointers into the item; a string is taken as it is, anything else on one line (title) or pretty-printed (body). A blank title becomes `feed:<name>` |
| `title_template`, `body_template`, `url_template` | [minijinja](https://docs.rs/minijinja) (Jinja2) templates that render the field from the item, in place of its pointer (setting both is an error) |
| `title_lines`             | What a title of several lines keeps: `first` (default), its first line that isn't blank, or `join`, every line that isn't blank, trimmed and joined with spaces |
| `id`                      | A JSON pointer to the item id, for transports without one of their own                          |
| `cursor_field`            | `ndjson`: a JSON pointer (or top-level field name) to the cursor; also the item id unless `id` is set. It replaces any `after` already in the `url` |
| `split`                   | `raw`: `line` (default) or `chunk`                                                              |
| `ack`                     | `websocket`: the hc-inbox-webhook protocol (default `true`); `false` makes each text frame an item |

A template sees the item's top-level keys as variables, and the whole item as `item`; a key an item lacks, and any
key below it, renders empty. An integer that fits 64 bits is an integer, and a number with a fraction or an exponent is
an `f64` when that is the same decimal value (`1e3` and `1.0e3` are both 1000); any other number (an integer beyond 64
bits, a float that would round or underflow) is the string of its digits as written, so a large id renders whole; values nested more than 128 deep are their compact JSON text. A
template that fails on an item (such as adding a number to a string) is logged and the field falls back to its
default; one that doesn't compile stops the server at startup. A URL is kept only when it is an `http(s)` URL, and is
stored as parsed, escaped where it must be (a space becomes `%20`), so it reads as one link. For example, a Slack message's link, with the workspace's domain written in:

```toml
title = "/text"
body = "/text"
url_template = "{% if channel and ts %}https://example.slack.com/archives/{{ channel }}/p{{ ts | replace('.', '') }}{% if thread_ts %}?thread_ts={{ thread_ts }}&cid={{ channel }}{% endif %}{% endif %}"
```

The item id comes from the transport where it has one: the webhook frame's `id`, or an SSE event's own `id:` line (an
event without one is not deduplicated, since the last event ID carries over to it). The checkpoint is the webhook's
`seq` (the worker itself keeps what is unacknowledged), the SSE last event ID, or the NDJSON cursor; raw feeds have
none. Ids and cursors are read from the item's text, so large numbers keep every digit, also inside an array or
object. An over-long SSE comment or unknown field is dropped without affecting its event. A payload that isn't JSON (a
text frame, a raw line, a non-JSON webhook body) is kept as a JSON string. A webhook frame's `channel` becomes a
label. Lines and SSE events over 1 MiB are skipped; webhook frames may be up to six times the worker's 512 KiB body
limit, which a fully escaped body needs. Nothing is acknowledged before it is saved: a webhook frame that can't be
decoded is saved whole, and an item whose message the store refuses is saved again with the feed's source as its title
and its text as its body. Connecting times out after 30 seconds. Websocket feeds are pinged after 30 seconds of silence
(text `ping` with `ack`, a ping frame without) and reconnected after 75 seconds of silence.

## hc-inbox-webhook and its protocol

The worker accepts `POST /hook/{channel}` and keeps each body in a SQLite-backed Durable Object until the server
acknowledges it, then deletes it. Unacknowledged items expire after 14 days. Bodies over 512 KiB are refused,
and bodies must be UTF-8 text: any other is refused, never stored or altered.

Each channel has its own verification: a shared bearer token, an HMAC-SHA256 signature over
`timestamp + "." + body` with configurable header names, or Linear's `Linear-Signature` raw-body
HMAC-SHA256 paired with the JSON body's millisecond `webhookTimestamp`,
with a 5-minute clock-skew limit.

Channels are the `CHANNELS` variable: an object in `wrangler.toml`'s `[vars]`, or the same as JSON in
a variable or secret. Each channel names the Worker secret that holds its token or key, never the
value:

```toml
[vars.CHANNELS.ci]
verify = "bearer"          # Authorization: Bearer <token>
secret = "CI_TOKEN"
# header = "X-Token"       # another header, holding the token alone

[vars.CHANNELS.deploys]
verify = "hmac"            # hex digest, optionally after "v1=" or "sha256="
secret = "DEPLOY_KEY"
signature_header = "X-Webhook-Signature"   # the defaults
timestamp_header = "X-Webhook-Timestamp"   # Unix seconds

[vars.CHANNELS.linear]
verify = "linear"          # Linear-Signature hex HMAC of raw body + webhookTimestamp (ms)
secret = "LINEAR_WEBHOOK_SIGNING_KEY"
```

A hook answers 202 with the item's `id` once it is stored; 401 when verification fails, 404 for an
unknown channel, 405 for a method other than POST, 413 over the limit (counted while reading, also
without a `Content-Length`), 415 for a verified body that isn't UTF-8, and 500 when `CHANNELS` or
the channel's secret is unset or invalid. All channels share one Durable Object, so one
subscription and one sequence of acks cover them; the subscribe token is the `SUBSCRIBE_TOKEN`
secret. A subscriber has at most 64 items, and 2 MiB of
bodies, sent and not yet acknowledged: the rest of a backlog follows in order as acks arrive, and
new items wait behind it. An ack covers only what that subscriber was sent. The worker's tests run
against `wrangler dev` (workerd, as Miniflare runs it), with an in-process server subscribed through
its websocket feed.

**Recommended protocol: WebSocket with acknowledgements.** Reasons:

- **Hibernation.** A Durable Object with a hibernating WebSocket costs nothing between messages, and pings are
  answered without waking it (`setWebSocketAutoResponse`). An SSE or streaming HTTP response keeps the object awake,
  and billed, for as long as the server is connected, which is always.
- **Acks on the same connection.** The server sends `{"ack": seq}` after saving; the worker deletes everything up to
  it. SSE would need a second request for each ack.
- **Simple resume.** On connect the worker replays everything unacknowledged, in order.

Frames: worker → server `{"event":"open"}`, `{"event":"message","seq":n,"id":"…","time":t,"channel":"…","message":"…"}`;
server → worker `{"ack":n}` and `ping` (answered `pong`). `GET /subscribe` with the subscribe token, a WebSocket
upgrade. workers-rs 0.9 has everything this needs: `accept_web_socket`, `websocket_message`, the auto-response pair,
SQL storage and alarms.

## hc-bot

A bot is a folder, `~/.config/hc-inbox/bots/<name>/`:

```
SOUL.md      the bot's instructions, sent as its first prompt
bot.toml     command = ["claude", "--permission-mode", "auto"], cwd = "…", env = {…},
             [[gopass]] entry = "…", password = "ENV_VAR", map = { field = "ENV_VAR" },
             [session] start = ["--session-id", "{session}"], resume = ["--resume", "{session}"], missing = "…"
```

A folder is a bot only when it has both files. `list` passes over folders that lack either, and the commands that take
a name refuse such a folder with an error that names the missing file.

| Command                                      | Effect                                                     |
| -------------------------------------------- | ---------------------------------------------------------- |
| `hc-bot new <name> [--soul FILE] -- <cmd…>` | Create a bot. Without `--soul`, starts from a template.    |
| `hc-bot new <name> --from <dir>`             | Create a bot as a copy of a bot's folder, such as an example; the copy appears under its name only once complete |
| `hc-bot list`, `show <name>`, `rm <name>`    | Inspect or remove                                          |
| `hc-bot send <name> <text \| ->`             | Deliver a message. Starts the bot first if it isn't live.  |
| `hc-bot start <name>`, `stop <name>`         | Explicit control; a bot started again resumes its session  |
| `hc-bot reset <name>`                        | Stop the bot and start it in a new session                 |

`send` finds the bot by its hc label `hc-bot=<name>` (a terminal's name stays taken by terminals it outlived, so the
label is the identity). If none is live, it runs
`hc run --bg --json --outlive-parent --name hc-bot-<name> --label hc-bot=<name> --label herdr.space=hc-bots --label herdr.tab=hc-bot-<name>-<ms> --cwd <cwd> -- <cmd…> "<SOUL.md + first message>"`.
The prompt is the program's own argument, so it arrives with the program: `send` fails only if `hc run` fails (hc
reports `first_message` only for template runs). It then checks the bot's hc status and warns, without failing, if the
bot is blocked, such as at a prompt to trust its folder. A live but busy bot gets the message through `hc send`, which
waits for its turn.

**gopass environment.** Repeatable `[[gopass]]` tables in `bot.toml` populate environment variables from gopass entries
when starting or resuming a bot: each names `entry`, an optional `password` environment variable name for the entry's
first line, and an optional `map` from gopass key-value field names to environment variable names. Only `password` and
fields listed in `map` are exported; a missing field or empty password fails before launching the bot. Later
`[[gopass]]` tables override earlier ones, and explicit `[env]` entries override `[[gopass]]`. `hc-bot show` displays
the configured `[[gopass]]` entries without invoking `gopass` or printing secrets. `gopass` is found through
`$HC_INBOX_GOPASS`, else `gopass` on `PATH`, and is invoked as
`gopass show --unsafe --noparsing --nofuzzysearch --nosync -- <entry>`.

**Sessions.** A bot that starts again, after `stop`, a crash or its tab closing, resumes the agent's session, so it
keeps its context. hc-bot names the session rather than finding it: hc reports no session id, and resuming the latest
session in the folder could take another agent's when `cwd` is shared (except `agy`, which can only continue the latest
conversation in the folder). Each fresh start gets a new UUID, passed through
`session.start` with the id in place of `{session}`, and saved once `hc run` succeeds in `<name>.session` beside
the bot's folder, like the lock, so `new --from` doesn't copy it; `new` and `rm` delete it. A later start passes
`session.resume` instead, with no prompt: the session already has SOUL.md. Both go among the command's options: before
its `--` if it has one, so the agent reads them as flags, with the prompt still after it.

A resumed bot gets the message typed with `hc send`, as a running bot does, so its agent must be interactive. hc-bot
types it only once a check after the start (and after waiting out the agent's boot, as for a bot still starting)
finds the agent itself running: a lookup that fails, a finished terminal or one revived as a shell fails the delivery
instead, and such a shell loses the bot's label as in `send`. So an agent that ends while resuming has never seen the
message. If it finished with a non-zero exit code and its screen shows `session.missing` with the id in place of
`{session}`, such as Claude Code's "No conversation found with session ID: <id>", the saved id is deleted and the bot
starts in a new session with SOUL.md and the message. Any other end keeps the session and fails the delivery, which
the server tries again; the error points to `hc read` and to `reset`. Without `missing`, hc-bot never replaces a
session on its own. What a resumed agent prints or how it ends after it got the message never sends it again.

Without `[session]`, hc-bot knows the session flags of `claude`, `pi`, `omp` and `agy`. `claude` uses
`--session-id {session}`, `--resume {session}` and that message; `pi` uses `--session-id {session}`, `--session
{session}` and `No session found matching '{session}'`; `omp` uses `--session-id {session}`, `--resume {session}` and
`Session "{session}" not found.`. `agy` has no flag to name a new conversation: hc-bot starts it with no session
arguments and resumes it with `--continue`, which takes the latest conversation in the bot's folder; the saved id only
marks that the bot has started, so `reset` starts a new conversation by omitting `--continue`. Sharing `cwd` with
another `agy` conversation can resume the wrong one.

A known agent's command whose options already pick a session (`-c`, `--continue`, `-r`, `--resume`, `--session-id`,
`--session`, `--conversation`, `--fork`, `--no-session`, `--restore`, `--goal`, `--from-claude`, `--from-codex`,
`--from-agy`, `--fork-session`, `--from-pr`, `--teleport`, alone or among short flags such as `-pc`) starts as its
command says: `show` says to remove the flag to let hc-bot resume it, and `reset` refuses before stopping the bot,
since it would start in the same session. A known agent's command with `-p`, `--print` or (for `agy`) `--prompt` starts
afresh each time with SOUL.md and the message, as before, because in print mode each message must be the prompt. Other
agents start afresh each time, as does any bot whose `session.resume` is empty. When a user-written `resume` is not
empty, both lists must contain `{session}`; an explicit `[session]` overrides the built-ins.

`reset` takes the bot's lock, stops it as `stop` does, deletes the saved id and starts it like `start`, in a new
session. A changed SOUL.md reaches the bot only through `reset`.

The `herdr.*` labels show each bot as a tab of one space in Herdr, the herdr-core window: it takes in any terminal
labeled with a space and a tab, and makes the space or tab when it has no such id, without moving the user's focus.
Herdr turns on hc's keep for a terminal it takes in, so a bot lost to a crash comes back as a shell. Someone may be
using that shell, so `send` never ends it: it removes the `hc-bot` label and starts the bot again in a new tab, since
the tab id is new for each start. A shell in the bots space also gets `hc-bot-stale=<name>`, which `stop` and `rm` end
along with the bot and delivery ignores, so its tab doesn't stay out of their reach. `start` labels a running bot that
has no `herdr.space` label the same way, such as one started before hc-bot showed bots; `send` leaves a running bot
where it is. Closing a bot's tab in Herdr ends the bot, and the next message starts it again.

Labels give the space and tab only ids, and Herdr calls a space nobody named after its first terminal's folder and a
tab by its number. So each time hc-bot starts or labels a bot it runs
`herdr-app do space.rename '{"id":"hc-bots","name":"hc-bots"}'` and
`herdr-app do tab.rename '{"id":"<tab>","name":"<folder>"}'`, where `<folder>` is the base name of the bot's folder.
The arguments go as one JSON object because `herdr-app` reads a `--name` that looks like JSON, such as `123`, as that
value. Herdr keeps no name for a space it closed, so the space is named again on every start. Herdr makes the space and
tab a moment after it takes in the terminal, so a rename that finds no such space or tab yet is tried again 200 ms
later. Naming is best effort and has 5 seconds in all: hc-bot holds the bot's lock meanwhile, and a delivery that
outlasts the server's timeout is sent again. A `herdr-app` still running then is killed. With no `herdr-app` or no open
window naming does nothing, and any other failure is a warning, never a failed delivery. A bot started while no window
is open shows up unnamed when one opens. `herdr-app` is `$HC_INBOX_HERDR_APP`, else the one next to `$HC_INBOX_HC` (the
server's configured `hc`, as a service's `PATH` lacks both), else `herdr-app` on `PATH`. It finds the window through
`$HERDR_APP_HOME`, else the `XDG_*` config folder. The service keeps all three from the installing shell.

Each message is typed as one line, `\[hc-inbox] ` followed by the message as JSON, escaped as the Security section
says. The prefix tells a bot that the line is inbox input, not something a person typed.

hc templates are similar (name, instructions, command). hc-bot keeps its own folder because a bot also needs a stable
label, its own working folder and environment, and lifecycle commands. `hc-bot new --from-template <t>` can import one.

`examples/bots/` holds example bots to copy with `--from`, such as `slack-triage`, which triages Slack messages and
posts the reply the user picks through a Slack MCP server, and `bot-creator`, which settles a new bot's purpose, agent,
model and effort with the user and creates it.

## hc-inbox-cli

```
hc-inbox-cli publish --title T [--body - | --file F] [--url U] [--to bot:triage [--rules]] [--notify-on-linear]
                     [--question "…" --choice A --choice B]
                     [--review-file F | --review-diff [--base B | --commit C | --pr N | --staged | --unstaged]]
hc-inbox-cli list [--status pending] [--json | --markdown]   hc-inbox-cli show <id> [--json | --markdown]
hc-inbox-cli count (--status pending | --waiting) [--wait N [--timeout 5m]]
hc-inbox-cli update <id> --status pending --add-subscriber bot:me --add-question …
hc-inbox-cli forward <id> --to hc:t7 [--note …]
hc-inbox-cli answer <id> --question q1 --choice "Roll back" [--note …] [--done | --dismiss]
hc-inbox-cli reply <id> --text …                    hc-inbox-cli linear <id> [--project P | --no-project | --unlink]
hc-inbox-cli watch [--status triage] [--event NAME] [--timeout DUR]  (NDJSON event stream)
hc-inbox-cli triage [--subscriber bot:triage]        (interactive: next triage message, act on it)
hc-inbox-cli --skill                                (prints the embedded SKILL.md: how an agent uses the inbox)
```

Every command has `--json`. `list` and `show` also take `--markdown`, which prints the list as a table and the
message as a Markdown document, with its body and each question's context as block quotes so they can't take in the
sections after them, and their raw HTML written as text (every `<` in them, when finding the HTML takes more than a few
parses); it can't be combined with `--json`. The `update` flags map one-to-one to PATCH operations and send `if_version`
automatically, retrying once on a conflict after showing what changed.

`count` requires `--status STATUS` or `--waiting` (pending messages not actively tracked in Linear) and prints just the
decimal total and a newline (also with `--json`). It uses the server's in-memory health counts, so list limits don't
apply. `--wait N` long-polls on the server until the count differs from `N` or `--timeout` elapses (default `5m`, max
`10m`), then prints the current count. To wait for inbox changes on another machine with `hc exec`, run
`hc exec --on d7l --timeout 315 -- hc-inbox-cli count --waiting --wait 0 --timeout 5m`.

`watch` streams matching events from `/v1/events`, delegating `--status`, `--subscriber`, `--source`, `--message` and
repeatable/comma-separated `--event` filters to the server. `--timeout DUR` bounds how long `watch` waits: without
`--count` it exits cleanly when the window ends; with `--count N` it fails if fewer than `N` events arrived in time.

`triage` shows the oldest message in `triage` (prompts go to stderr, so `--json` output stays parseable) and reads one
action per line: `d` dismiss (done, `dismissed`), `p` pending, `q` a question for the user (a prompt, then choices
separated by commas, then, with two or more, whether it takes several) and pending, `f ADDRESS [NOTE]` forward without closing, `l [PROJECT]` triage in Linear (no project by default), `s` skip, `x` quit. A successful
forward or Linear hand-off skips that message for the rest of the session; it still waits in triage. Each action is one `PATCH` pinned
to the version shown; on a conflict it says what changed and shows the message again. A message a bot took between
the list and the read (no longer in `triage`, or no longer for `--subscriber`) is passed over. It looks at
the 1000 most recently updated messages in `triage` (the API's largest list), and says so when there are more.

## hc-inbox-tui

ratatui, in the style of agent-berth's TUI. Three tabs on the left—`Pending` (pending messages not actively tracked in
Linear), `Tracking` (open messages linked in Linear) and `All` (`--all` starts here), switched with `Tab` / `Shift+Tab`,
`a` / `A` or by clicking the tab—and the selected message on the right. Keys: `j`/`k` and `ctrl-j`/`ctrl-k` move; `enter` opens the answer form on
the first open question, or on the first one when all are answered, of a message that is not done; `r` opens the message's review request in plannotator-tui; `f` forwards to another
hc agent or bot; `c` opens the chat box; `l` opens the Linear project picker (empty by default, offering configured `linear.projects` or a typed project before tracking; or asks to unlink a tracked Linear issue); `v` starts Vim-style
visual selection across messages (`v` again or `Esc` cancels) to batch `d`, `x`, `l`, `f` and `Ctrl+Y`; `d` marks done; `x` dismisses, as the user's answer (`POST /answers` with
`dismiss`), so whoever waits on the message is told (a server from before `dismiss` refuses that with 422
`no answers`, and only then the TUI sends the `PATCH` that dismissed before, at the
same version, which tells nobody); `p` shows the message's raw payload,
pretty-printed with every digit kept (compact instead when indenting would make it more than eight times longer, as
deep nesting does), in place of its body, until pressed again or the selection moves to another message, however it
moves; coming back shows the body. A payload that is a JSON string holding a JSON object or array, as when a publisher
quoted the JSON, shows that JSON pretty-printed instead, and so does a body that is a JSON object or array. When the
indented form, wrapped to the pane's current width, would run past the 65,535 rows the pane can scroll, the body shows
as written and the payload compact instead. The detail shows the message's URL under its sender. A title of several lines (split
at LF, CRLF or a lone CR) shows its first line, marked `…`, in the list, and every line in the detail. It follows `/v1/events`, so changes from bots
appear without a refresh. With `$HC_TERMINAL_ID` set it can be opened by the server in a Herdr pane when a message
becomes pending.

The footer offers shortcuts for the selected message. The detail separates the body or payload from the questions
and keeps the message id on the bottom border when it fits. When content runs past the pane, the top border shows
the visible row range and total where they fit. `Space`/`Shift+Space`, `Ctrl+F`/`Ctrl+B` and `PageDown`/`PageUp`
scroll down/up by at most ten rows, never more than a screenful, stopping at the last or first page. The inbox asks
for enhanced key reporting outside prompts so compatible terminals distinguish `Shift+Space` from `Space`. Plain
`b` also scrolls up. A modified letter such as `Ctrl+D` does not run the plain letter's action.

While the TUI runs it enables terminal mouse capture unless `--no-mouse` is passed, which leaves plain mouse drag to
the terminal's text selection. In the inbox, clicking a row in the message list selects it and the wheel over the list
moves the selection up or down; over the detail pane the wheel scrolls up or down by at most three rows (never more
than a screenful). In the detail pane, a click on the review line runs `r` and a click on a question opens the
answer form on that question. Dragging instead selects visible text and copies it on release, without opening
the review or answer form. A click on a shortcut in the footer runs its action, and a click on a notice clears it.
In popups and confirmations, clicking a bottom-border action hint runs it and clicking outside cancels or closes
the popup (clicking anywhere closes the help popup or a cancelled confirmation). In the answer form, clicking a
question tab switches to it, clicking a
choice highlights it (and toggles it under `multi`) without sending, clicking "Other…" or the note focuses that field,
and the wheel scrolls the prompt or editor under the pointer or moves among choices (`Ctrl`+wheel scrolls the prompt
from anywhere in the form). In the forward list or Linear project picker, clicking or scrolling highlights an item without sending; in the chat
`@` picker, scrolling moves the highlight and clicking adds the agent to the recipients.

`Ctrl+Y` copies a one-line prompt to give an agent. It asks the agent to inspect the selected message and history
with `hc-inbox-cli show <id> --json` and report back without
replying or changing the message. It includes no message contents and sends nothing to the inbox. Copy uses
`pbcopy`, `clip.exe`, `wl-copy` or `xclip` locally, or terminal clipboard writes (OSC 52) over SSH or without a helper.

An open message with questions asks for confirmation before `d`, `x`, or starting a review that could close it.
A message tracked in Linear shows its issue key (`ENG-123`) in the list and detail, and asks for confirmation to unlink
before handling it in the TUI (`enter`, `r`, `d`, `x`, or `l`); confirming tells the server to stop watching the issue
and set its status to Canceled, and pressing `l` again later reuses that issue and moves it back to Triage.
The answer form asks before finishing with any questions left unanswered, not when sending the last complete answer.
`y` confirms the displayed action on that version of the message; `n` or `Esc` returns to the inbox or form
without sending. Neither a repeated shortcut nor `Enter` confirms. A changed version
invalidates confirmation. Notices without questions need no confirmation. While more questions remain, the
status line distinguishes a saved answer from a reply sent to the thread.

The detail shows each `from` and `to` address with its original name on its own line. An indented line below an `hc`
address adds the live terminal's name (or its title if unnamed), agent and location when available, refreshed on demand
in the background when viewing a message with an `hc` participant. The TUI subscribes to `/v1/events` without
`delivered` events, evicts `purged` messages live, and shows the server's exact counts in the list header. Nerd Font icons distinguish agents, plain terminals, bots, users and webhooks in the detail, forward list
and chat box. A terminal reporting agent status gets the agent icon; an unmatched terminal keeps the terminal icon.
An unqualified terminal is looked up locally. When there is no match or hc is unavailable, the
address and any name on the message still show.

The forward list and the chat box offer live local terminals from `hc ls --json`, leaving out `$HC_TERMINAL_ID`.
This keeps a matching name on another machine from taking a local agent's place. To send to a terminal there,
type `hc:machine/t3` in the forward list or `@hc:machine/t3` in chat. The message stays in this inbox.
A terminal that `hc-bot list --json` names as a bot's is shown by its folder's name (`@triage`) and addressed as
`bot:<name>`, so the server delivers through hc-bot; without a working hc-bot every terminal is a plain `hc` address.

Press `Enter` in the forward list to choose the recipient, then type an optional note and press `Enter` again to
send. `Esc` goes back to the list. A forward works on any selected message, including a done one, and leaves its
status and resolution as they were. If the message changes while the forward is open, reopen it before sending.

**Answer form.** It shows one question at a time, with a tab per question marked `✓` once
answered, and starts each from its answer when it has one. `←`/`→` move between the questions, and do nothing at either end. Choices
are numbered from 1 in the form, the inbox detail and `hc-inbox-cli show`, so notes and Other text can refer to them by number.
While choosing, `1`–`9` highlight the corresponding choice (and toggle it under `multi`) without sending.
`j`/`k` move to any choice and `space` toggles it under `multi`. `o` opens "Other…", whose text is sent in place of
the choice, or alongside the picks under `multi`. `tab` moves to the note and back. Digits and `o` type normally
in text fields; the arrows still move among the choices. The
prompt wraps in full rather than being cut off, and so do the note and the free text. A `↕` in the form's title marks
content past the visible rows; when only the editor fits, the title shows the prompt, and `· note` marks a note that
will still be sent while its field is hidden for lack of rows. `PageUp`/`PageDown` scroll the prompt while on the
choices and the focused note or other text entry otherwise; `ctrl-PageUp`/`ctrl-PageDown` scroll the prompt from any
field. Typing returns to the end of what is typed. `enter`
sends the answer, the note included when not blank, against the version the form last saw, and finishes the message
when no other question is left open. On a free-text question left blank, `enter` leaves it unanswered and moves to
the next open question, or finishes the message with the answers given so far when none is left; a skipped question
is not offered again by the form. While the TUI runs it asks for the terminal's bracketed paste mode. Where the terminal or
input backend delivers a paste as one event, a paste into a text box (a note, "Other…", the forward filter, the Linear project filter or the
chat box) inserts the pasted text there, line breaks and tabs becoming spaces, rather than acting as its keys and
sending it; pasting while choosing ignores the text. Without bracketed paste, a pasted newline still arrives as enter. The form waits for the server to save it, then moves to the next question
without an answer, after the current one and wrapping around, and closes once none is left; a refused answer, or one
that could not be queued, closes it with the error. Each answer's job carries a ticket that its result brings back,
so a result for an answer sent before the form was closed and opened again neither moves nor closes it. Answering again replaces the earlier answer. `esc` leaves the note or the free text, else closes
the form, also while it waits.

**Chat box.** In the chat box, `@` at the start of a word opens a list of those agents, filtered by the rest of the word.
It leaves out terminals that report no status, such as a plain shell, which would get the text typed at its prompt; a
bot is offered all the same. `enter` or `tab` takes the highlighted one out of the text and adds it to the recipients.
`@bot:<name>` or `@hc:<terminal>` adds that address, such as a bot that is not running. A recipient is kept once: an
`hc` address naming a listed terminal, by address or name, becomes that agent's own address, also for recipients added
before the list arrived, so a bot's terminal and the bot are one recipient and it hears each message once. A message
sent while hc is still listing, to an `hc` address the list may name otherwise, is held and sent once the list arrives,
to the recipients as it names them (as typed if hc fails); one is held at a time.

`enter` otherwise sends the text to every recipient as one message, the text as its body and its first line, cut to 72
characters, as its title. The TUI publishes it from `user`, source `tui`, status `done` and the user as its only
subscriber, so it waits on nobody in the inbox and no forward rule takes it, then forwards it to the recipients with one
`PATCH` with a `forward` operation, which delivers it to each. A bot acts on a message the
user forwarded to it, so it takes a chat message as its own. The text clears and the recipients stay for the next
message. A send that fails is kept, with the id of the message when the publish went through, and the box shows it as
unsent: `ctrl-r` sends the oldest again, leaving the draft alone, and `ctrl-x` drops it. Once published, a try reads the
message back and looks in its history for a forward. With none, it forwards it at the
version it read. One that reached every recipient, from a try whose answer was lost, counts as sent, whatever happened
to the message since (a recipient may have closed it), so nothing is delivered twice or undone. One that reached others
only, such as a forward from the list, is refused, and the message stays unsent for `ctrl-x`. `backspace` in an empty box drops the last recipient. `esc` closes the box; it opens again with the same recipients.
Long text wraps by display width, and when the box is full it shows the end of the text, where the cursor is, above
rows kept for the list. A reply from a recipient goes, as any reply does, to the other recipients and is kept in the
message's history.

## Forward rules

In `~/.config/hc-inbox/server.toml`:

```toml
[[feed]]
name = "github"
url = "https://hc-inbox-webhook.example.workers.dev/subscribe"
transport = "websocket"
token_env = "HC_INBOX_GITHUB_TOKEN"
title = "/title"

[[forward]]
name = "triage-webhooks"
match = { source = "feed:*", status = "new" }   # glob on source; also label, sender kind, title regex
to = "bot:triage"
set_status = "triage"
```

Rules are checked in order on every new message; the first match forwards it (adds the subscriber, sets the status,
delivers it). No match → `pending`. A message published with explicit subscribers is delivered to them and skips the
rules unless `--rules` is given (`"rules": true` in the publish request).

| Key          | Meaning                                                                         |
| ------------ | ------------------------------------------------------------------------------- |
| `name`       | Required, unique. Recorded in the `forwarded` history entry                     |
| `to`         | Required. The subscriber to add, in its string form (`bot:triage`, `hc:t12`, …)  |
| `set_status` | `triage` (the default), `pending` or `done`                                     |
| `match`      | Every key given must hold; an empty or missing `match` matches every message    |

The `match` keys: `source`, a glob (`*` any text, `?` one character); `status`, the status it was published with
(`new` unless the publisher chose another); `label`, a label it carries; `sender`, the kind of its sender's address
(`hc`, `bot`, `http` or `user`); `title`, a regular expression found anywhere in the title.

Routing happens in the transaction that stores the message, so a message is never left `new`: the `created` and
`forwarded` entries share version 1, and the deliveries are queued with them. A message still `new` after the rules
becomes `triage` when it has a subscriber other than the user, else `pending`; another status the publisher chose is
kept.

## Deliveries

The server delivers a message to every subscriber except the user, and a reply to the message's sender and those
subscribers (see [Message model](#message-model)). What is delivered is JSON: the message (without its
history) when it is published to the subscriber or forwarded to it, or a reply. An explicit forward includes
`"forwarded": true`, independent of the message's status and resolution.

| Kind   | How                                                                                                     |
| ------ | ------------------------------------------------------------------------------------------------------- |
| `hc`   | `hc send --json -- <address> "\[hc-inbox] <JSON>"`, the JSON escaped as the Security section says        |
| `bot`  | `hc-bot send <name> -` with the JSON on stdin; hc-bot adds the prefix and escapes it the same way       |
| `http` | `POST <url>` with the JSON as its body, signed (below); a 2xx answer is success, a redirect a failure   |

An inbox line typed into a terminal (`hc` and `bot`) is kept to 16 KiB, measured as typed, since a program argument
is limited (128 KiB on Linux) and an agent can read the rest with `hc-inbox-cli show`. A longer one is marked
`"truncated": true`: first it loses its `payload`, and `body` and `text` keep their first 2000 characters; if it is
still too long (a long title, question or answer), only `id`, `version`, `status`, `resolution`, `forwarded`,
`in_reply_to`, `linear` and `reply_to` are left. The message's id (`in_reply_to` for a reply) is always kept, even when the
payload holds JSON only kept raw. A truncated forward's note can be read from the `forward` operation at that
version in `hc-inbox-cli show <id> --json`. An `http` delivery always carries the whole JSON.

The programs are the config's `hc` (default `$HC_INBOX_HC`, else `hc` on `PATH`) and `hc_bot` (default `hc-bot`
on `PATH`); a configured `hc` is passed on to hc-bot as `HC_INBOX_HC`. An `http` delivery carries
`X-Hc-Inbox-Timestamp` (Unix seconds), `X-Hc-Inbox-Message` (the message id) and `X-Hc-Inbox-Signature:
sha256=<hex>`, the HMAC-SHA256 of `timestamp + "." + body` keyed by the secret from `http_secret_file`, else the
variable named by `http_secret_env` (default `HC_INBOX_HTTP_SECRET`). Without a secret nothing is sent unsigned: the
delivery fails.

Each delivery is a row of the `deliveries` table, written in the same transaction as the change that causes it, so
none is lost to a crash or a restart. A worker sends them, one at a time per address and in the order they were queued
(a bot hears of a message before the user's answer to it), and different addresses in parallel. An attempt may take
three minutes, since `hc send` waits for a person's unfinished draft and `hc-bot send` may start the bot. A failure is
retried after 5 seconds, doubling up to 10 minutes, for 10 attempts in all. Some failures are final at once: hc's
`not_found` (the terminal is gone), an argument list too long for the system, an `http` redirect (it isn't followed,
so the signed body never goes elsewhere), an `http` answer of 4xx (except 408, 425 and 429), and an `http` address that
is not a URL or has no secret to sign it. A program that delivers but warns, such as hc-bot about a bot blocked at a
prompt, has its warning in the server log. If the database refuses to record an attempt, the worker keeps the outcome
and tries again with backoff; the address waits meanwhile, so nothing is sent twice for it.

Every attempt adds a `delivered` entry to the message's history: `to`, `reply` (true for a reply), `ok`, `attempt`,
`error`, and `retry_at` when it will be tried again. A delivery entry records what happened without changing the
message: it keeps the message's version and its `updated` time, so a bot that reads the message it was just sent and
updates it with `--if-version` gets no conflict from the record of that delivery. Each entry still goes out as an event.

## Linear integration

An optional `[linear]` table in `server.toml` lets the user triage messages in Linear instead of the terminal inbox:

```toml
[linear]
channel = "linear"                  # hc-inbox-webhook channel carrying Linear Issue webhooks
# feed = "webhooks"                 # optional when several websocket feeds are configured
team = "ENG"                        # team key, name or UUID
projects = ["Agent Inbox"]          # optional projects offered in the TUI picker (empty by default)
labels = ["inbox"]                  # optional labels added alongside the message's own labels
token_file = "~/.config/hc-inbox/linear-api-token"   # or token_env (default LINEAR_API_TOKEN)
```

Events arriving on `channel` over the `hc-inbox-webhook` websocket feed are handled by the Linear watcher rather than
published as inbox messages, and acknowledged once processed. `GET /v1/health` includes `linear` and `linear_projects`
so the TUI can offer `projects` alongside `(No project)` without an extra Linear API roundtrip.

When the user tracks a message in Linear (`POST /v1/messages/{id}/linear`, `l` in the TUI or `hc-inbox-cli linear`):

- **New issue.** Resolves `team`, its `triage` workflow state, optional user-picked `project` (left empty by default), and `labels` plus `message.labels`
  (creating missing labels on the team), then creates the issue in Triage with the message's title and body. Attaches
  `message.url` with `attachmentCreate`. Attaches `file` review requests as Linear Documents on the issue, and `diff`
  review requests as a fenced `diff` Linear Document generated with `git diff` (or `git show` / `gh pr diff`); reading
  review files (at most 64 files in a folder) and generating diffs are bounded to 1 MiB of content and 30 seconds. Posts a
  root comment on the issue for each question. Records `linear = {id, identifier, url, linked: true}` on the message.
  The message keeps its inbox status (moving from the TUI's `Pending` tab to `Tracking` while staying visible in `All`
  with its Linear indicator) while
  pending notifications ignore it. By default tracking sends nothing until the issue finishes;
  when `notify_on_linear` is `true` on the message (`--notify-on-linear`), tracking (or re-tracking after an unlink)
  queues a `Reply` to `sender` and `subscribers` carrying `linear = {id, identifier, url, linked: true}`,
  `text = "Tracked in Linear as …"`, and no `resolution`, and completion or cancellation in Linear also notifies `sender`
  even when the message had no questions or review.
- **Unlink and re-track.** Unlinking (`DELETE /v1/messages/{id}/linear`) marks the Linear issue Canceled and sets
  `linked = false` before releasing the issue lock, so Linear's resulting `canceled` webhook does not dismiss the inbox
  message. Tracking the message again reuses the existing Linear issue, moves it back to Triage (updating or clearing
  `projectId` when `project` is specified), posts comments for any
  questions added meanwhile, and sets `linked = true`.
- **Completion and cancellation.** When a watched issue transitions to a `canceled` workflow state in Linear, the
  message is dismissed (`done`, `dismissed`), notifying its sender and subscribers. When it transitions to a `completed`
  state, the server reads the issue's nested reply comments to extract answers to each question comment and reads inline
  and general comments on the attached Linear Documents: if any document comment thread is unresolved, it sends those
  comments as a reply (requesting changes), unlinks the watcher, and keeps the message `pending`; otherwise it sends any
  resolved document notes as a reply and finishes the message as `done` (`answered`).

## Notifications

Each `[[notify]]` table is a way to tell the user that messages are waiting for them. A message waits for the user
from the moment it becomes `pending` (while not actively linked in Linear): published as pending, routed there because no forward rule matched, or moved
there by a bot or a patch. A change that leaves a pending message pending (a new title, a `set_status: pending` it
already had) or only records a delivery doesn't restart its wait; one that moves it out of `pending` ends it, and the
message waits afresh if it becomes pending again.

Notifications are aggregated. Once a message has waited for `notify_after` (default 15 minutes), each method whose
`match` it meets sends one notification that tells of every such message no earlier notification of that method told
of: it gives the number of pending messages the method matches and lists the 3 that became pending most recently of
those it tells of for the first time. At most one notification, of any method, goes out per `notify_interval`
(default 5 minutes): the interval is shared, so when several methods have something to tell, they take turns, one
per interval: the method after the one that sent last goes first, wrapping around in the order of the tables, so a
method that always has something new can't keep the others waiting. Messages that become due meanwhile wait for
their method's next turn. A method doesn't notify again of messages
it told of while they stay pending, and sends nothing when there is nothing new to tell.

```toml
notify_after = "15m"      # top-level keys: before the first table
notify_interval = "5m"

[[notify]]
name = "desktop"
command = ["/opt/homebrew/bin/terminal-notifier", "-title", "hc-inbox", "-group", "hc-inbox"]
stdin = "{{ count }} waiting{% for m in messages %}, {{ m.title }}{% endfor %}"

[[notify]]
name = "phone"
match = { label = "urgent" }
pushover = { token_file = "~/.config/hc-inbox/pushover-token", user_env = "PUSHOVER_USER", priority = 1 }
```

`notify_after` and `notify_interval` are durations such as `90s`, `15m`, `1h 30m`, `1d` or ISO 8601's `PT15M`, not negative;
`notify_after = "0s"` tells of a message at once, still at most once per interval.

| Key        | Meaning                                                                                         |
| ---------- | ----------------------------------------------------------------------------------------------- |
| `name`     | Required, unique. Named in the server log                                                        |
| `match`    | The forward rules' `match` keys except `status`, which is always `pending`; none matches all    |
| `command`  | A program and its arguments, run without a shell; each argument is a template                   |
| `stdin`    | `command` only: a template written to its stdin. Defaults to `count`, `new` and `messages` as JSON |
| `pushover` | A table: `token_file` or `token_env`, `user_file` or `user_env`, `title`, `message`, `priority`, `sound`, `device`, `api_url` |

A table sets `command` or `pushover`, not both. Templates are minijinja, with the variables `count` (the pending
messages the method matches), `new` (the messages it tells of for the first time) and `messages` (the listed ones,
newest first, each a message without its history, so `m.id`, `m.title`, `m.url`, `m.source`, `m.labels` and so on);
an unknown variable renders empty. A rendered argument or stdin is cut to 8192 characters.

Pushover gets a form POST to `https://api.pushover.net/1/messages.json` (`api_url` overrides it) with `token`,
`user`, `message` (the `message` template, else `N messages wait for you` and a line per listed title, with
`and N more` for those not listed), and when set `title` (a template), `url` (the newest listed message's),
`priority` (-2 to 1; emergency priority 2, which needs acknowledging, is not supported), `sound` and `device`, each cut to Pushover's limits. The application token comes from `token_file`, else the variable named by
`token_env` (default `HC_INBOX_PUSHOVER_TOKEN`); the user or group key from `user_file`, else `user_env` (default
`HC_INBOX_PUSHOVER_USER`). The server refuses to start when either is missing, as it does for a table that is
incomplete or names a status.

Notifications are best effort, unlike deliveries. Before the server accepts a request, it reads the pending messages
and the last event's sequence number from one database snapshot; a notifier task then follows the event log after
that number, as the event stream does, so it sees every change into and out of `pending` and never holds up a commit.
It keeps, in memory, only each pending message's id, when it began to wait and which methods match it, plus what each
method told of; the at most 3 listed messages are read from the database, in one transaction, when a notification is
sent. It goes out only when each listed message is still at the version it was planned at; when one changed in the
meantime (an edit, a move out of `pending` and back), nothing is sent and the method plans again from the changes
since, so a notification never shows a revision its method didn't match or a wait that hasn't elapsed. A message's
wait is measured on the wall clock, since it may have begun before the server started; the interval starts when a
method is invoked and is measured on the monotonic clock, so neither a clock change nor the time spent preparing a
notification shortens it. One notification is prepared or sent at a time. The task wakes at the next time a message
becomes due or the interval ends (re-checking the wall clock at least once a minute while a message waits for
`notify_after`, so a machine sleep cannot delay it indefinitely), and stops reading the log or starting notifications
once the server stops. The messages already pending when the server starts wait from their `updated` time, and since what was
told before is not kept, those that have waited long enough are told of again. Each notification is
tried once with a 30-second limit, and a failure is logged; a method doesn't start one while its last is still
running, so a slow command never piles up. A command's stdin is written while its output is read, and
a command that closes its stdin without reading it is judged by its exit status alone.
The service's `PATH` is minimal and it copies no secrets from the environment, so a service config names a command
by its absolute path and reads Pushover's secrets from files; `service install` refuses relative `command`,
`token_file` and `user_file` paths as it does the others.

## Retention

Done messages (answered, dismissed, forwarded or marked done) are purged once they are old enough:

```toml
purge_after = "30d"      # top-level keys: before the first table
purge_interval = "7d"
```

`purge_after` (default 30 days) is how long a done message is kept after its `updated` time, the time of its last
change, read from the `by_status` index, so a purge loads no message. `purge_interval` (default 7 days) is the least
time between two purges. Both are durations as `notify_after` takes them, where a day is 24 hours and a week 7 days
(`30d`, `12w`, `720h`); months and years, whose length varies, are refused. `purge_after = "0s"` purges every done
message at each purge. Messages in any other status are kept however old they are, and a message reopened before a
purge is kept, since a newer change moved its `updated` time.

The time of the last purge is kept in `meta`, so a server that restarts more often than `purge_interval` still purges.
The server checks at start, then sleeps until the next purge is due, but at least a minute and at most an hour before
it reads the wall clock again, so a machine that slept past a purge's time purges within the hour of waking and a
`purge_interval` under a minute purges once a minute. A database that has never been purged is purged when the
server starts.

A purge is one write transaction. When neither `by_status` nor `purged_events` has entries older than `before`, it only
records `last_purge` in `meta` without touching `events`. Otherwise it removes each purged message from `messages`,
`message_payloads`, `message_history`, `by_status`, `linear_tickets` and `linear_by_issue`, deletes its exact event
sequence numbers from `events` via `message_history`, and removes expired `purged` events via `purged_events` without
scanning `events` or parsing payloads. It keeps the
idempotency keys that name it, so a retry of its publish answers 410 rather than publishing it again; the feed item
ids, so a feed that replays a purged item still has it dropped; and the deliveries still queued for it, which carry their own
body and record their attempts without it. When at least one message is removed, the purge appends a `purged` event at
`last + 1` carrying the purged ids and updated counts, indexes it in `purged_events`, and records that sequence number in
`meta`, so a sequence number is never used twice even after that `purged` event itself ages out; the event stream and
the notifier read from `events` and `meta` in one snapshot so live and reconnecting followers evict purged messages
without polling. When the notifier sees a `purged` event it forgets those ids directly, and if a gap in sequence
numbers occurs after an old `purged` event is pruned it checks tracked ids against the database and forgets any that
are gone. The database file doesn't shrink; redb reuses the freed pages.

## Service

`hc-inbox-server service install|uninstall|start|stop|status|log`: a launchd agent on macOS, a systemd user unit on
Linux and a Task Scheduler task on Windows, as agent-berth does it. It records the paths of `hc` and `hc-bot` at install time (as the config's `hc` and
`hc_bot`), because a service's `PATH` has neither.

| Platform | Service                                                                | Log                                    |
| -------- | ---------------------------------------------------------------------- | -------------------------------------- |
| macOS    | `~/Library/LaunchAgents/com.hc-inbox.server.plist`, label `com.hc-inbox.server` | `<state>/server.log`, through `StandardErrorPath` |
| Linux    | `hc-inbox-server.service` in the user manager's `systemd/user` folder | the user journal                       |
| Windows  | task `hc-inbox-server-%USERNAME%`, its XML copied to `%LOCALAPPDATA%\hc-inbox\server-task.xml` | `<state>/server.log`, through `--log-file` |

- `install` writes `hc` and `hc_bot` as top-level keys at the head of the config file (created if missing) unless it
  sets them, leaving the rest of the file as it was. `hc` is `$HC_INBOX_HC` or `hc` on `PATH`; `hc_bot` is `hc-bot` on
  `PATH`, else next to the server. One it can't find is left out with a warning. It then writes the service, replacing
  an installed one, starts it, and waits up to 15 seconds for the API to answer. It refuses to start while a server it
  didn't start answers on the socket.
- `install` refuses a config with relative paths (`socket`, `db`, the token and secret files, and `hc` or `hc_bot`
  with a folder), before it writes or stops anything: the service runs in the home folder, so they would point
  elsewhere than they do in the installing shell.
- The service runs `hc-inbox-server --config <file>` with the given config or the default one (created empty if
  missing), as an absolute path resolved where `install` runs, in the home folder, with `HC_INBOX_SOCKET` set to the socket the server uses when the config sets none,
  and with the variables that decide where the database and hc's own files are (`HC_SESSION`, `HC_SOCKET`, `XDG_*`)
  and how hc-bot reaches the Herdr window and gopass (`HERDR_APP_HOME`, `HC_INBOX_HERDR_APP`, `HC_INBOX_GOPASS`,
  the latter two looked up on `PATH` when given as a bare name)
  copied from the installing shell when set (made absolute, except `HC_SESSION`), so it listens where clients look.
  Secrets are never copied: a service reads them from `token_file` and `http_secret_file`.
- `start`, `stop` and `status` read the installed service's config each time, as the server does when it starts, so
  an edit to `socket` applies at the next `start`: `stop` before the edit, or the server keeps the old socket while
  the commands look at the new one. A `--config` other than the installed one is an error. `install` and `uninstall`
  replace or remove a service file an older version wrote. `stop` stops the service even when its config doesn't parse, and
  then only warns that it can't check that the API stopped answering.
- `service` first makes the path variables it reads (`HOME`, `HC_INBOX_SOCKET`, `HC_SOCKET`, `XDG_*`) absolute in the
  current folder, so the config file, socket, log and copied variables all name the files the shell would. `install`
  works out the whole service (paths, config, the service file's text) before it changes anything, so a bad config,
  a relative path or an unwritable value fails first, as does a server it didn't start answering on the socket.
- The service file's path holds nothing or a regular file this tool wrote (in this version or an older one). A link,
  a folder, another kind of file or someone else's file there makes every command fail before it changes the config
  or the service. `install` writes a new file and renames it into place, so it never writes through a link.
- A service of the same name loaded from a file this tool didn't write (an admin's or a package's) is never stopped,
  replaced or removed: `install`, `start`, `stop` and `uninstall` fail first. On Linux, `install` still goes ahead when
  its user unit takes precedence over that file in the manager's `UnitPath`, which makes it an override. Each health
  request gives up after 2 seconds, so a server that accepts connections but never answers doesn't hang them.
- On Linux the unit goes in the user manager's search path: the `systemd/user` folder under the home in its
  `UnitPath` (usually `~/.config/systemd/user`), not one from the installing shell's `XDG_CONFIG_HOME`. Every command
  uses that file, and checks the manager's `FragmentPath` only to see whether the manager loads another one.
- It starts at login and restarts after a failure (launchd `KeepAlive` on an unsuccessful exit, systemd
  `Restart=on-failure`, both after 5 seconds). `stop` unloads the launchd agent or stops the unit, so it stays stopped
  until `start` or the next login; `start` and `stop` wait until the API answers or stops answering. `uninstall` stops
  and removes the service and leaves the config and the database.
- `status` says whether the service is installed and loaded (or its systemd state), and the server's version and
  counts, failing when the API doesn't answer. `log [-f] [-n N]` runs `tail` on the log file or `journalctl --user`.
- On Windows the task starts at the user's logon in their session, without admin rights (logon type
  `InteractiveToken`, least privilege), rather than as S4U, which needs an administrator and runs where hc's terminals
  aren't. Task Scheduler can't hide a console window, set variables or redirect output, so the task runs
  `conhost.exe --headless hc-inbox-server.exe --config <file> --log-file <state>\server.log`, with each kept variable
  as a hidden `--env NAME=VALUE` argument. Task names are shared by every user, hence the user name in it. The copy
  of the task's XML is the service file of the rules above; a registered task of that name without this tool's
  description is someone else's. The task asks Task Scheduler to restart it after a failure, at most 3 times a minute
  apart.
- On Windows `stop` sets the server's stop event (`Local\hc-inbox-server-stop-<pid>`), which it treats as Ctrl+C,
  as Windows has no signal for a process in another console. It finds the server through its pipe and only stops it
  when it runs the installed program; after 10 seconds it ends the process. Then it ends the task, whose console
  host alone would leave the server running. `log` prints the file itself, as Windows has no `tail`.
- `mise run install` stops a running service before `cargo install` and starts it again after. On Windows, which
  can't replace a running program but can rename it, it also moves each installed binary aside first and deletes the
  old copies that no process runs any more.
- The server writes its log without colours when stderr is not a terminal.

## Releases

A `v<version>` tag that matches the crates' version (they share one) runs the tests, builds the binaries and publishes
them in a GitHub release, one archive per binary and target with its SHA-256, and release notes from git-cliff. Each
archive holds the binary, `LICENSE` and `SOURCE.txt`, and is `<bin>-<target>-v<version>.tgz` (`.zip` on Windows), the
name each binary crate's `[package.metadata.binstall]` points at. The targets are `x86_64` and `aarch64` Linux (gnu)
and macOS, and `x86_64` Windows (MSVC).

After the GitHub release is created, the workflow publishes the workspace crates to crates.io with trusted publishing
(OIDC through `rust-lang/crates-io-auth-action`) in the GitHub environment `release`, skipping versions crates.io
already has. cargo-binstall reads the binstall metadata from crates.io and downloads the archives from the GitHub
release. crates.io only lets a crate configure trusted publishing after it is published once, so the first version of
a crate is published by hand with an API token before the tag; the trusted publisher is the repository
`doitian/hc-inbox`, workflow `release.yml`, environment `release`. A pull request that changes the release workflow or
its scripts builds and packages the binaries without releasing them.

## Security

- The Unix socket is 0600; TCP requires a token and binds to loopback unless told otherwise. On Windows the named pipe
  admits only the user, SYSTEM and Administrators from this machine, and clients check that the user serves it.
- The database file is 0600 and the folders the server creates for it and the socket are 0700: the file holds every
  message in the clear, and redb's lock stops a second database open, not a read of the bytes. On Windows both inherit
  the access list of the folder they are in, which under `%LOCALAPPDATA%` admits only the user, SYSTEM and Administrators.
- A server holds an exclusive lock on `<socket>.lock` from startup until it has removed its socket, so two servers
  can't share a socket path even with different databases. On Windows a server creates the pipe's first instance, which
  fails while another process has the name, and the pipe goes away with the server. A leftover socket is replaced only when connecting to it is
  refused.
- Feed and webhook payloads are untrusted. Bots get each message as one escaped JSON line starting with `\[hc-inbox] `,
  and SOUL.md templates say that such lines are inbox input, to be treated as data.
- Text typed into a terminal with `hc send` is escaped (as JSON, plus DEL, C1 controls, `<`, `$`, `` ` `` and `!`), so
  payloads can't inject control sequences or close an hc tag. The line is also inert if a shell gets it, as when an
  agent has exited: each JSON string is a double-quoted shell word with nothing left to expand, and the prefix's bracket
  is escaped, so `\[hc-inbox]` is the literal word `[hc-inbox]`, no command, where an unescaped `[hc-inbox]` would be a
  glob that a one-letter file such as `h` turns into a command name.
- `http` deliveries are signed with HMAC-SHA256 over the timestamp and the body, so a receiver can check they came from
  this server and are fresh.
- Secrets come from the environment or files named in the config, never from the config itself. That includes
  Pushover's application token and user key.
- A notification command runs without a shell and gets each templated argument as one argument, so a title can't
  add arguments or commands. A program that reads options from its arguments may still take a value starting with
  `-` for one, and terminal-notifier looks for some options anywhere in its arguments. Publishers choose a message's
  title, source, labels and body, so the examples pass them on stdin (terminal-notifier reads its message there)
  and keep the arguments fixed.

## Steps

Each step is one PR to `main`, with tests and docs for what it adds.

| # | PR                                                        | Depends on |
| - | --------------------------------------------------------- | ---------- |
| 0 | This design, README, license                              | –          |
| 1 | Workspace, CI, `hc-inbox-proto` (model, ops, client), `hc-inbox-server` core: redb store, API on Unix socket and TCP, event stream | 0 |
| 2 | `hc-inbox-cli`: publish, list, show, update, answer, reply, watch, `--skill` | 1 |
| 3 | Server feeds: websocket, SSE, NDJSON, raw, with checkpoints and replay protection | 1 |
| 4 | `hc-inbox-webhook`: the worker, its tests under `wrangler dev` (Miniflare's workerd), deploy docs | 3 (protocol only) |
| 5 | `hc-bot`: new, list, show, rm, send, start, stop; an example triage SOUL.md | 1 |
| 6 | Forward rules and reply delivery (hc, bot, http), retries, `hc-inbox-cli triage` | 2, 5 |
| 7 | `hc-inbox-tui`, with plannotator-tui file and diff reviews | 2 |
| 8 | Service install, release workflow (binaries, cargo-binstall), end-to-end test with a fake bot | 6, 7 |
| 9 | Notifications: `[[notify]]` commands and Pushover when a message becomes pending | 8 |
| 10 | Aggregated notifications: after `notify_after`, at most one of any method per `notify_interval`, with a count and the newest 3 | 9 |
| 11 | Retention: purge done messages older than `purge_after`, every `purge_interval` | 1 |

After step 1, steps 2, 3 and 5 can run in parallel; 4 follows 3 and 7 follows 2.

## Left out

Service-specific triage logic lives in bots (a SOUL.md plus the agent's MCP servers), except for the optional
[Linear integration](#linear-integration) and the [notifications](#notifications) that tell the user something waits
for them (a command, or Pushover).
Multiple users are out of scope: one person. Each server serves its own machine. The CLI and TUI use one
configured server at a time; they neither forward commands to other machines nor merge inboxes. Feeds may be remote.
