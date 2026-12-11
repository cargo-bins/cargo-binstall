# cargo-binstall

Installs Rust binaries from prebuilt release artifacts (the crate's own
releases, then QuickInstall, then `cargo install`). User docs: README.md,
SUPPORT.md (crate-author metadata), HELP.md (CLI, generated), SIGNING.md.

## Layout

- `crates/bin`: the `cargo-binstall` CLI (args, settings, tokens, logging).
- `crates/binstalk`: library core, install ops in `src/ops/`.
- `crates/binstalk-fetchers`: `GhCrateMeta` (pkg-url templates), `QuickInstall`, signing.
- `crates/binstalk-downloader`: the shared HTTP client and the extractors.
- `crates/binstalk-{registry,git-repo-api,manifests,bins,types}`, `atomic-file-install`,
  `detect-targets`, `fs-lock`, `normalize-path`, ...: see each crate's Cargo.toml.
- `e2e-tests/*.sh` / `*.py`: end-to-end tests against the built binary.

## Commands

`justfile` drives CI; the plain cargo equivalents:

- Check: `cargo check --workspace`; lint: `cargo clippy --no-deps -- -D clippy::all`,
  `cargo fmt --all -- --check`, `cargo doc --no-deps --workspace`.
  CI sets `CARGO_BUILD_WARNINGS=deny`, so warnings fail.
- Unit tests: `cargo nextest run` (each test is its own process), `cargo test --doc`.
- Docs derived from code: `just update-docs` (HELP.md, SUPPORT.md generated sections,
  README table), checked by CI.
- e2e: `cargo build -p cargo-binstall && bash e2e-tests/run_tests.sh <name> target/debug/cargo-binstall`.
  `crates/bin` needs Rust >= its `rust-version`: `rustup toolchain install stable`
  if older. Details: [.claude/docs/e2e-tests.md](.claude/docs/e2e-tests.md).

**PR CI doesn't run e2e** (the merge queue does), so a green PR can still be
dequeued. When a diff changes log text or how many/which HTTP requests an
install makes, grep `e2e-tests/` for it and run the affected scripts locally
before pushing.

## Rules

- Simplicity wins: small diffs that touch as few places as possible, no
  speculative features or options, no hardcoded target lists or per-crate memory.
- Never print, log or put in errors any token or credential (GitHub token,
  registry token, netrc/mirror passwords, credentials in URLs). Redact URLs.
- Keep one shared `reqwest` client; keep HTTP/3 support.
- Extractors need not reproduce the archive's layout, but symlinks stay real symlinks.
- Fewer HTTP requests is a goal; don't trade simplicity for micro-savings.
- PR descriptions: `Closes #N` / `Fixes #N`, one keyword per issue, verify the issue exists.

## Agent workflow

- Don't comment on GitHub (comments, reviews, replies) on any PR or issue
  where anyone besides the person you're working for takes part. Give that
  person the text instead; agents must not speak for them.
- Before opening a PR: have the branch reviewed hard by a separate reviewer
  session (bar in [.claude/docs/review.md](.claude/docs/review.md)) and fix
  the findings. Then show the person you're working for the diff locally in
  a PR-like view (e.g. `plannotator review`) and address their comments. Open the PR only
  after that.

Code style: [.claude/docs/code-style.md](.claude/docs/code-style.md).
Reviews (quality bar, tone, GitHub workflow): [.claude/docs/review.md](.claude/docs/review.md).
