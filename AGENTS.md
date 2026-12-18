# Agent Instructions

## Project

- `docs/design.md` is the spec. Follow it; when a change needs to differ from it (an API
  shape, a protocol, the scope of a step), agree on it first and update the design in the
  same PR.
- One Cargo workspace, Rust edition 2024, crates under `crates/`. `crates/hc-inbox-webhook`
  (a Cloudflare Worker built to Wasm) is excluded from the workspace so `cargo test` stays
  native.
- Before pushing, run `mise run check`, or by hand: `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings` and `cargo test`, in the workspace and with
  `--manifest-path crates/hc-inbox-webhook/Cargo.toml`. A change to the worker also needs
  `mise run webhook:check` (wasm32 clippy) and `mise run webhook:e2e` (its tests under
  `wrangler dev`, which needs Node). Add tests for what a change adds.
- The worker has its own `Cargo.lock`, which also locks `hc-inbox-server` and `hc-inbox-proto`
  (path dev-dependencies of its tests). When their dependencies change, `mise run check`
  updates it; commit the change, or CI's `--locked` build of the worker fails.
- No comments that only restate what the code or its name already says.

## Commit messages

git-cliff (`cliff.toml`) auto-generates `CHANGELOG.md` and release notes from
the first line of each commit. Start it with a prefix:

- `fix` → Fixed
- `add`, `implement`, `support`, `introduce`, `check` → Added
- `rework`, `refactor`, `rename`, `remove`, `drop`, `make`, `scope`, `always`, `run`, `report` → Changed
- `docs`, `chore`, `ci`, `build`, `test`, `bump` → omitted

Append `!` to any prefix (e.g. `add!`) to mark a breaking change; the commit
moves to ⚠️ Breaking Changes and the `!` is stripped from the rendered entry.

Use imperative mood, lowercase verb, no trailing period; details go in the
body. Regenerate with `mise run changelog` before tagging a release.

## Pull requests

Title PRs with the same naming pattern as commit messages (prefix + imperative
mood). Prefer squash merging so the PR title lands on `main` as a single,
changelog-friendly commit.
