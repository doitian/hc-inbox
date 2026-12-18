#!/usr/bin/env bash
# Runs the worker under `wrangler dev` (workerd, as Miniflare runs it) with tests/test.env, then
# every test in this crate against it. Extra arguments go to `cargo test`.
# $WRANGLER overrides the wrangler command; $HC_INBOX_WEBHOOK_PORT the port (default 8799).
set -euo pipefail
cd "$(dirname "$0")/.."

port=${HC_INBOX_WEBHOOK_PORT:-8799}
url=http://127.0.0.1:$port
read -r -a wrangler <<<"${WRANGLER:-npx --yes wrangler@4.176.0}"
tmp=$(mktemp -d)

# Its own process group, so stopping it also stops workerd.
set -m
"${wrangler[@]}" dev --ip 127.0.0.1 --port "$port" --env-file tests/test.env \
  --persist-to "$tmp/state" --show-interactive-dev-session=false >"$tmp/wrangler.log" 2>&1 &
pid=$!
set +m
stop() {
  kill -- -"$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  rm -rf "$tmp"
}
trap stop EXIT

# The first run builds the worker, which takes a while.
for _ in $(seq 600); do
  if curl -s -o /dev/null "$url/"; then
    break
  fi
  if ! kill -0 "$pid" 2>/dev/null; then
    cat "$tmp/wrangler.log"
    exit 1
  fi
  sleep 1
done

status=0
HC_INBOX_WEBHOOK_URL=$url HC_INBOX_WEBHOOK_REQUIRED=1 cargo test "$@" || status=$?
if [ "$status" -ne 0 ]; then
  tail -n 50 "$tmp/wrangler.log"
fi
exit "$status"
