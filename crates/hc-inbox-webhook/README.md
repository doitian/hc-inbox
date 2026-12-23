# hc-inbox-webhook

A Cloudflare Worker, in Rust with [workers-rs](https://github.com/cloudflare/workers-rs), that
receives webhooks for hc-inbox-server. It keeps each body in a SQLite-backed Durable Object until the
server, subscribed over a hibernating WebSocket, acknowledges it. The server needs no public address.

- `POST /hook/<channel>`: verified with the channel's bearer token, HMAC-SHA256 signature, or
  Linear webhook signature,
  at most 512 KiB, and UTF-8 text: any other body is refused, never stored or altered. Answers
  `202 {"id": "…"}` once stored.
- `GET /subscribe` with `Authorization: Bearer <SUBSCRIBE_TOKEN>`: the WebSocket the server's
  `websocket` feed connects to. It replays everything unacknowledged, in order, then sends new
  items as they arrive, with at most 64 items (and 2 MiB of bodies) awaiting acknowledgement at a
  time. `{"ack": n}` deletes everything up to `n` that was sent; `ping` is answered `pong` without
  waking the object.

Items nobody acknowledges are deleted after 14 days. See
[the design](../../docs/design.md#hc-inbox-webhook-and-its-protocol) for the frames.

## Deploying

You need a Cloudflare account (SQLite-backed Durable Objects are on the free plan), Rust with the
`wasm32-unknown-unknown` target, and Node for `npx wrangler`. From this folder:

```sh
rustup target add wasm32-unknown-unknown
npx wrangler@4.176.0 login
```

**Channels.** Add one table per channel to `wrangler.toml`. `secret` names the Worker secret that
holds the token or key:

```toml
[vars.CHANNELS.ci]
verify = "bearer"
secret = "CI_TOKEN"

[vars.CHANNELS.deploys]
verify = "hmac"
secret = "DEPLOY_KEY"

[vars.CHANNELS.linear]
verify = "linear"
secret = "LINEAR_WEBHOOK_SIGNING_KEY"
```

| Key                | Meaning                                                                      |
| ------------------ | ---------------------------------------------------------------------------- |
| `verify`           | `bearer`, `hmac` or `linear`                                                 |
| `secret`           | The name of the secret with the token or HMAC key                           |
| `header`           | `bearer`: where the token is. `Authorization` (default) takes `Bearer <token>`; any other header holds the token alone |
| `signature_header` | `hmac` / `linear`: default `X-Webhook-Signature` (`hmac`) or `Linear-Signature` (`linear`). `hmac` signs `timestamp + "." + body`; `linear` signs the raw body and checks the JSON body's `webhookTimestamp` (ms) within 5 minutes |
| `timestamp_header` | `hmac`: default `X-Webhook-Timestamp`. Unix seconds, within 5 minutes of the worker's clock |

Channel names are 1 to 64 letters, digits, `.`, `_` or `-`. To keep the channel list out of the
repository, set `CHANNELS` as a secret holding the same object as JSON instead.

**Secrets.** One for the subscriber, and one for each channel:

```sh
openssl rand -hex 32 | npx wrangler@4.176.0 secret put SUBSCRIBE_TOKEN
npx wrangler@4.176.0 secret put CI_TOKEN
npx wrangler@4.176.0 secret put DEPLOY_KEY
```

Deploy with `npx wrangler@4.176.0 deploy` (or `mise run webhook:deploy` from the repository
root). The build runs `worker-build`, which it installs with `cargo install` the first time. Then point each
sender at `https://hc-inbox-webhook.<account>.workers.dev/hook/<channel>`.

**Cloudflare Workers Builds.** Set **Root directory** to `crates/hc-inbox-webhook` so Wrangler
finds `wrangler.toml`. Install Rust and the `wasm32-unknown-unknown` target in the build step.
Use `PATH="$HOME/.cargo/bin:$PATH" npx wrangler@4.176.0 deploy` as the deploy command, without
`--cwd`. To check the bundle locally without uploading it, run `mise run webhook:deploy -- --dry-run`.

**The server.** Subscribe to the worker in `~/.config/hc-inbox/server.toml`, with the subscribe
token in a file or the environment:

```toml
[[feed]]
name = "webhooks"
url = "https://hc-inbox-webhook.<account>.workers.dev/subscribe"
transport = "websocket"
token_file = "~/.config/hc-inbox/webhook-token"
title = "/title"          # a JSON pointer into the body, if the senders have one
```

Each webhook becomes a message with source `feed:webhooks`, its channel as a label and its body as
the payload.

## Sending a signed webhook

```sh
body='{"title":"Deploy failed"}'
time=$(date +%s)
sig=$(printf '%s.%s' "$time" "$body" | openssl dgst -sha256 -hmac "$DEPLOY_KEY" -hex | awk '{print $NF}')
curl -X POST https://hc-inbox-webhook.<account>.workers.dev/hook/deploys \
  -H "X-Webhook-Timestamp: $time" -H "X-Webhook-Signature: $sig" -d "$body"
```

| Status | Meaning                                                      |
| ------ | ------------------------------------------------------------ |
| 202    | Stored until the server acknowledges it                      |
| 401    | Missing or wrong token, signature or timestamp               |
| 404    | No such channel                                              |
| 405    | Not a POST                                                   |
| 413    | Body over 512 KiB, with or without `Content-Length`          |
| 415    | Body isn't UTF-8 text                                        |
| 500    | The channel's secret or `CHANNELS` is unset or invalid; see `wrangler tail` |

## Developing

The crate is outside the Cargo workspace. Verification and the frames are plain Rust with native
unit tests; the Worker glue builds for `wasm32-unknown-unknown` only.

```sh
cargo test                                         # unit tests; the worker tests skip
cargo clippy --lib --target wasm32-unknown-unknown -- -D warnings
scripts/e2e.sh                                     # every test, against wrangler dev
npx wrangler@4.176.0 dev --env-file tests/test.env # the worker on :8787, test channels
```

`scripts/e2e.sh` starts `wrangler dev` (workerd, as Miniflare runs it) with `CHANNELS` unset and
checks that a hook answers 500. Then it starts it with the channels and secrets in `tests/test.env`
and runs the tests in `tests/worker.rs` against it: verification, the size limit, replay in windows
and acks, `ping`, and hc-inbox-server's websocket feed saving and acknowledging webhooks, including
a backlog of several windows, across a restart. Set `$WRANGLER` to use another wrangler command. The 14-day expiry is
tested as arithmetic; its alarm firing isn't exercised.
