#!/usr/bin/env bash
# Publishes the workspace crates whose current version crates.io does not have yet. Cargo publishes the selected
# packages in dependency order and waits for each to show up in the index, so a run that stopped halfway can be resumed.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

packages=$(cargo metadata --no-deps --format-version 1 --locked |
  jq -r '.packages[] | select(.publish != []) | "\(.name) \(.version)"')
pending=()
total=0
while read -r name version; do
  [ -n "$name" ] || continue
  total=$((total + 1))
  code=$(curl -sS --retry 3 --retry-delay 1 -o /dev/null -w '%{http_code}' -H 'User-Agent: hc-inbox-release' \
    "https://crates.io/api/v1/crates/$name/$version")
  case $code in
    200) ;;
    404) pending+=("$name") ;;
    *)
      echo "crates.io answered $code for $name $version" >&2
      exit 1
      ;;
  esac
done <<<"$packages"

if [ "$total" -eq 0 ]; then
  echo "no publishable crates found" >&2
  exit 1
fi
if [ "${#pending[@]}" -eq 0 ]; then
  echo "all $total crates are already published"
  exit 0
fi

args=()
for name in "${pending[@]}"; do args+=(-p "$name"); done
cargo publish --locked "${args[@]}"
