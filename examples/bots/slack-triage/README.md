# Slack triage bot

An example hc-bot that triages Slack messages sent to you. For each one it either dismisses it (status `done`,
resolution `dismissed`) or escalates it to your inbox with two or three drafted replies and `Ignore`. When you answer in
the inbox (pick a draft, optionally with a note, or type your own reply), it posts that reply in the Slack thread, as
you, and marks the message done. When it can't post, it leaves a pending notice in your inbox with the reply to post
by hand. Messages you forward to it from the inbox (`f`) are triaged the same way.

| File        | What it is                                                                   |
| ----------- | ---------------------------------------------------------------------------- |
| `SOUL.md`   | The bot's instructions, sent as its first prompt. Edit "Voice" to taste.     |
| `bot.toml`  | The agent: `claude --permission-mode auto`                                   |
| `README.md` | This file. It is copied with the rest, and the bot ignores it.               |

## Install

```sh
hc-bot new slack-triage --from examples/bots/slack-triage
```

Or copy the folder to `~/.config/hc-inbox/bots/slack-triage/`. A folder there is a bot only when it has both
`SOUL.md` and `bot.toml`. `SOUL.md` names the bot `slack-triage` (it adds `bot:slack-triage` as a subscriber to hear
your answers): under another name, replace it there too.

## Connect Slack

The bot reads threads and posts replies through a Slack MCP server. Slack's own, at `https://mcp.slack.com/mcp`, signs
in with OAuth and acts as you. Add it for the bot's folder only, then run Claude Code there once by hand:

```sh
cd ~/.config/hc-inbox/bots/slack-triage
claude mcp add --transport http --scope local slack https://mcp.slack.com/mcp
claude      # trust the folder, then /mcp → slack → authenticate; check that it lists tools to read a thread and send a message
```

A `local` server belongs to the folder Claude Code runs in, which is the bot's folder unless `bot.toml` sets `cwd`; if
it does, run these commands there instead. The run by hand matters: a bot that hc-bot starts has nobody to answer the
prompt to trust its folder or to sign in to Slack, and hc-bot only warns when the bot is stuck at one. Your Slack
workspace may need an admin to allow the MCP server first.

Any other Slack MCP server that can read a thread and post a message as you works the same way: add it instead of this
one. `SOUL.md` names the tools by what they do, so different tool names are fine.

In `auto` permission mode, Claude Code decides whether each tool call is safe to run. If it holds back the posts you
chose, allow the posting tool by the name `/mcp` shows for it, such as:

```toml
command = ["claude", "--permission-mode", "auto", "--allowedTools", "mcp__slack__slack_send_message"]
```

## Get Slack messages into the inbox

The bot triages what the inbox sends it; something else has to turn Slack messages into inbox messages. Each one's
payload must be the Slack message event, with `channel`, `ts`, `user`, `text` and `thread_ts` when it is in a thread,
on its own or inside the Events API envelope (`{"event": {…}}`). Without `channel` and `ts` there is no thread to answer
in, and the bot leaves the message pending for you.

Slack's Events API signs its requests its own way and verifies the URL first, so it can't post to
[hc-inbox-webhook](../../../crates/hc-inbox-webhook/README.md) directly. Use a small relay of your own, such as a Slack
app subscribed to the events you want (direct messages, mentions), that does one of these:

- On the machine that runs the server, publish each event straight to the bot:

  ```sh
  printf '%s' "$event_json" | hc-inbox-cli publish --to bot:slack-triage --label slack \
    --title "Slack message from $user_name" --payload - --idempotency-key "slack:$channel:$ts"
  ```

- Or POST it to a hc-inbox-webhook channel named `slack` (with its bearer token), and route that channel to the bot
  in `server.toml`:

  ```toml
  [[forward]]
  name = "slack"
  match = { source = "feed:webhooks", label = "slack" }
  to = "bot:slack-triage"
  ```

Messages from Slack are untrusted: `SOUL.md` tells the bot to treat them as data and to post only the reply you chose,
only in the thread it came from.
