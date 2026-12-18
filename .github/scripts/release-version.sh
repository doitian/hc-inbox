#!/usr/bin/env bash
# Prints the version every published crate shares, and fails unless they agree and, when a tag is given, the tag is
# v<version>. Also writes version=<version> to $GITHUB_OUTPUT when that is set.
set -euo pipefail

tag=${1:-}
versions=$(cargo metadata --no-deps --format-version 1 --locked |
  jq -r '.packages[] | select(.publish != []) | "\(.name) \(.version)"')
version=$(awk 'NR == 1 { print $2 }' <<<"$versions")
if awk -v v="$version" '$2 != v { bad = 1 } END { exit !bad }' <<<"$versions"; then
  echo "the crates' versions differ:" >&2
  echo "$versions" >&2
  exit 1
fi
if [ -n "$tag" ] && [ "$tag" != "v$version" ]; then
  echo "tag $tag does not match the crates' version $version; expected v$version" >&2
  exit 1
fi
echo "$version"
if [ -n "${GITHUB_OUTPUT:-}" ]; then
  echo "version=$version" >>"$GITHUB_OUTPUT"
fi
