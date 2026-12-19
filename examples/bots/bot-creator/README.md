# Bot creator

An example hc-bot that creates other bots. It talks with you, over inbox questions or directly in its terminal, to
settle the new bot's name, purpose, agent (`claude` or `pi`), model and effort (pinned or the agent's default). Once
you confirm the summary, it runs `hc-bot new`, writes the new bot's `SOUL.md`, `bot.toml` and `README.md`, checks it
with `hc-bot show`, and tells you what to set up by hand. It never starts the bots it creates, and changes or removes
an existing bot only when you name it and confirm the change.

| File        | What it is                                                                                         |
| ----------- | -------------------------------------------------------------------------------------------------- |
| `SOUL.md`   | The bot's instructions, sent as its first prompt.                                                  |
| `bot.toml`  | The agent: `claude --model opus --effort high --permission-mode auto`, with the bots' folder added |
| `README.md` | This file. It is copied with the rest, and the bot ignores it.                                     |

## Resuming

The `bot.toml` it writes lets the new bot resume its session after a restart. For `claude`, hc-bot manages the session
itself, so the command must not pick one (`-c`, `-r`, `--session-id`) or run one-shot (`-p`). For `pi`, it adds:

```toml
[session]
start = ["--session-id", "{session}"]
resume = ["--session", "{session}"]
missing = "No session found matching '{session}'"
```

## Install

```sh
hc-bot new bot-creator --from examples/bots/bot-creator
```

It runs in its own folder, with `--add-dir ..` giving it the folder that holds the bots, `~/.config/hc-inbox/bots`, so
it may write their files. Don't trust that parent folder: Claude Code trusts every folder under a trusted one, so each
bot in it would skip its own trust prompt. A bot that hc-bot starts has nobody to answer Claude Code's prompt to trust
its folder, so run Claude Code in bot-creator's folder once by hand:

```sh
cd ~/.config/hc-inbox/bots/bot-creator && claude
```

## Use

```sh
hc-inbox-cli publish --to bot:bot-creator --title "New bot" --body "A bot that summarizes GitHub notifications"
```

Or forward a message to `bot:bot-creator` from the inbox. Over the inbox, it asks its questions as pending messages;
answer them there. Or start it with `hc-bot start bot-creator`, open its tab in Herdr's `hc-bots` space and talk to it
in the terminal.
