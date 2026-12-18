#!/usr/bin/env bash
# Packages each built binary of TARGET as dist/<bin>-<target>-v<version>.tgz (.zip on Windows) with the license, and
# writes its SHA-256 next to it. Checks first that the binary reports the version being released.
set -euo pipefail

usage="usage: $0 TARGET VERSION BIN..."
target=${1:?$usage}
version=${2:?$usage}
shift 2
[ $# -gt 0 ] || { echo "$usage" >&2; exit 2; }

root=$(cd "$(dirname "$0")/../.." && pwd)
dist="$root/dist"
mkdir -p "$dist"
case $target in
  *-windows-*) ext=.exe suffix=.zip ;;
  *) ext='' suffix=.tgz ;;
esac

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi
}

for bin in "$@"; do
  binary="$root/target/$target/release/$bin$ext"
  [ -f "$binary" ] || { echo "missing binary: $binary" >&2; exit 1; }
  reported=$("$binary" --version | tr -d '\r')
  if [ "$reported" != "$bin $version" ]; then
    echo "$bin reports '$reported', not '$bin $version'" >&2
    exit 1
  fi

  stage=$(mktemp -d)
  cp "$binary" "$stage/"
  cp "$root/LICENSE" "$stage/"
  printf '%s %s is licensed under MPL-2.0. See LICENSE.\nSource code: https://github.com/doitian/hc-inbox/tree/v%s\n' \
    "$bin" "$version" "$version" >"$stage/SOURCE.txt"
  name="$bin-$target-v$version$suffix"
  rm -f "$dist/$name"
  if [ "$suffix" = .zip ]; then
    (cd "$stage" && 7z a -tzip "$dist/$name" "$bin$ext" LICENSE SOURCE.txt >/dev/null)
  else
    tar -czf "$dist/$name" -C "$stage" "$bin$ext" LICENSE SOURCE.txt
  fi
  rm -rf "$stage"
  (cd "$dist" && sha256 "$name" >"$name.sha256")
  echo "$dist/$name"
done
