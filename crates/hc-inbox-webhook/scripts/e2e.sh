#!/usr/bin/env bash
# Runs the worker under `wrangler dev` (workerd, as Miniflare runs it) and tests it: first with
# CHANNELS unset, which every hook must report as a 500, then with tests/test.env for every test
# in this crate. Extra arguments go to `cargo test`.
# $WRANGLER overrides the wrangler command; $HC_INBOX_WEBHOOK_PORT the port (default 8799).
set -euo pipefail
cd "$(dirname "$0")/.."

port=${HC_INBOX_WEBHOOK_PORT:-8799}
url=http://127.0.0.1:$port
read -r -a wrangler <<<"${WRANGLER:-npx --yes wrangler@4.176.0}"
tmp=$(mktemp -d)
pid=

stop() {
  if [ -n "$pid" ]; then
    kill -- -"$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    pid=
  fi
}
trap 'stop; rm -rf "$tmp"' EXIT

# Serves the worker with the given env file, in its own process group so stopping it also
# stops workerd. The first start builds the worker, which takes a while.
serve() {
  set -m
  "${wrangler[@]}" dev --ip 127.0.0.1 --port "$port" --env-file "$1" \
    --persist-to "$tmp/state-$(basename "$1")" --show-interactive-dev-session=false \
    >"$tmp/wrangler.log" 2>&1 &
  pid=$!
  set +m
  for _ in $(seq 600); do
    if curl -s -o /dev/null "$url/"; then
      return
    fi
    if ! kill -0 "$pid" 2>/dev/null; then
      cat "$tmp/wrangler.log"
      exit 1
    fi
    sleep 1
  done
  echo "wrangler dev didn't start" >&2
  exit 1
}

serve tests/unconfigured.env
status=$(curl -s -o /dev/null -w '%{http_code}' -X POST -H 'Authorization: Bearer test-ci-token' \
  -d '{}' "$url/hook/ci")
stop
if [ "$status" != 500 ]; then
  echo "with CHANNELS unset, a hook answered $status, not 500" >&2
  tail -n 50 "$tmp/wrangler.log"
  exit 1
fi

serve tests/test.env
status=0
HC_INBOX_WEBHOOK_URL=$url HC_INBOX_WEBHOOK_REQUIRED=1 cargo test "$@" || status=$?
if [ "$status" -ne 0 ]; then
  tail -n 50 "$tmp/wrangler.log"
fi
exit "$status"
