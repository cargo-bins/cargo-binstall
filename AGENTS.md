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
  if older. Details, sandbox failures, other OSes: [.claude/docs/e2e-tests.md](.claude/docs/e2e-tests.md).

**PR CI doesn't run e2e** (the merge queue does), so a green PR can still be
dequeued. When a diff changes log text or how many/which HTTP requests an
install makes, grep `e2e-tests/` for it and run the affected scripts locally
before pushing.

**CI (merge queue too) unit-tests only crates whose files changed**, so a
dependency bump or `Cargo.lock`-only change can break another crate's tests
unseen: run `cargo nextest run` locally, or dispatch `ci.yml` on the branch.

## Rules

- Simplicity wins: small diffs that touch as few places as possible, no
  speculative features or options, no hardcoded target lists or per-crate memory.
- Never print, log or put in errors any token or credential (GitHub token,
  registry token, netrc/mirror passwords, credentials in URLs). Redact URLs.
- Keep one shared `reqwest` client; keep HTTP/3 support.
- Extractors need not reproduce the archive's layout, but symlinks stay real symlinks.
- Fewer HTTP requests and a smaller binary are goals: measure the release
  binary's size for new dependencies; don't trade simplicity for micro-savings.
- Rate limits: `api.github.com` is the scarce one (60/h per IP without a
  token, 1,000/h per repository for an Actions `GITHUB_TOKEN`). For public
  repos prefer git ls-refs, `github.com` pages and release downloads, which
  cost no API quota. Use the shared `Client`: it limits per host and waits
  out short limits (up to 2 minutes). Ask once per run, and remember a
  refusal (401/403/429) too; then fall back (never past a required
  verification) or fail with a message that says what to do. Never wait out
  an hourly limit.
- One concern per PR: fixes, tests or dependency switches for other code go
  in their own PR, even when found along the way.
- Dependencies: no Dependabot ignore/pin rules. A crate whose types cross
  another dependency's API moves together with that dependency.
- PR descriptions: `Closes #N` / `Fixes #N`, one keyword per issue, verify the issue exists.
  In a release PR everything below `### Release notes` is published: no footer
  or attribution there (re-read the body after editing; some tools add one).

## Agent workflow

- Never reply on GitHub to a comment or review by anyone other than the
  person you're working for, on any PR or issue, including PRs you opened.
  Tell that person about it and let them answer.
- Don't comment on GitHub (comments, reviews, replies) on any PR or issue
  where anyone besides the person you're working for takes part. Give that
  person the text instead; agents must not speak for them. One exception:
  on a PR you opened, answer each of that person's own review comments with
  one threaded reply.
- Before opening a PR: have the branch reviewed hard by a separate reviewer
  session (bar in [.claude/docs/review.md](.claude/docs/review.md)) and fix
  the findings. Then open it as a draft for the person you're working for
  to review on GitHub (no local preview step).
- After pushing review fixes or any larger change, get a fresh review of the
  new commits; a reviewer only reviews, the author fixes.

Code style: [.claude/docs/code-style.md](.claude/docs/code-style.md).
Reviews (quality bar, tone, GitHub workflow): [.claude/docs/review.md](.claude/docs/review.md).
