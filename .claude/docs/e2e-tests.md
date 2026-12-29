# e2e tests

Each `e2e-tests/<name>.sh` or `<name>.py` runs the built binary against real or
local servers; `run_tests.sh` picks the `.py` one if it exists.
`justfile` lists them (`e2e-test-<name>` recipes, `just e2e-tests` runs all in
parallel, some are OS-specific).

## When they run

Not in PR CI: `release-dry-run` in `.github/workflows/ci.yml` builds the
release packages and runs `just e2e-tests` on them (`if: github.event_name !=
'pull_request'`). For a PR that means the merge queue, so a PR that breaks one
stays green and is dequeued with a CI failure later, which also drops
auto-merge.

They run on every release package, foreign ones emulated (qemu-user for
non-x86 Linux, Rosetta for x86_64 macOS), many tests at once. An install there
takes many times longer than alone (`release-packages.yml` sets `JUST_JOBS`
for emulated Linux and a 120 s resolution timeout for all packages), so timing
assertions need wide margins. Before blaming the code for a flake, check
binstall's own `Done in` time in the log: slow emulation or runners caused
most flakes so far. Merge-queue timeouts waiting for macOS runners are a
runner shortage, not the PR; no workarounds.

## Running locally

```sh
cargo build -p cargo-binstall
bash e2e-tests/run_tests.sh http-faults target/debug/cargo-binstall
```

`run_tests.sh` copies the binary to a temp dir and uses a fresh `CARGO_HOME`.
`crates/bin` needs a toolchain >= its `rust-version`; if the local stable is
older, `rustup toolchain install stable` (or the pinned version) first.

Tests that serve the packages from a local HTTPS server (`HttpsServer` in
`lib/e2e.py`, needs python3) are quick to run while iterating, e.g.
`http-faults`, `target-arch`, `signing`, `unpack-limit`, `mirror`,
`per-bin-pkg-url`, `multicall-bins`, `old-bins`, `host-compat` (Linux);
`shared-package` and `candidate-repos` still resolve crates on crates.io. The rest hit crates.io /
GitHub and may need `GITHUB_TOKEN` to avoid rate limits. `artifactory-mirror`
needs docker and only runs in CI.

## What they assert on

- **Log text.** Scripts grep cargo-binstall's output (e.g. `pkg-url-hint.sh`).
  Before changing a `debug!`/`info!`/`warn!` message, `grep -rn "<old text>" e2e-tests/`.
- **Request sequences.** Tests such as `http-faults` give paths canned
  responses (`routes`), consumed one per request, so adding or dropping a
  request (e.g. a probe before the download) shifts them. Others assert on
  `HttpsServer.requests()` (every request) or `.downloads()` (full-body
  downloads, e.g. `shared-package`).

Update the scripts in the same PR as the change.

## Unit tests in a sandbox, other OSes

Unit tests that need the network or `ssh-keygen` fail in bare sandboxes
(`apt-get install openssh-client`); check main fails the same way before
calling it a regression. Windows- or macOS-only code can't run in a Linux
sandbox: dispatch `ci.yml` on the branch (every package with e2e, all
crates' unit tests, some Windows unit tests); for anything else (e.g. unit
tests on macOS) push a temporary workflow and drop it before the PR.
