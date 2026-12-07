# Agent notes

## Environment

- `cargo`/`rustc` on PATH are mise shims with no configured version and fail.
  Build/test with the rustup toolchain bin first on PATH:
  `PATH="$HOME/.rustup/toolchains/stable-aarch64-apple-darwin/bin:$PATH" cargo check ...`

## Verification

- Integration shard: `cargo test -p sai_cli --test check_empty_source`
- Workspace unit tests: `cargo test --workspace`
- Format: `cargo fmt --check` (run `cargo fmt` before committing)

## Workflow

- Do not push doc-only commits to a PR branch while its CI is pending — every
  push re-triggers the full three-platform matrix. Pin design-doc findings on
  a separate branch or hold them until after merge.
