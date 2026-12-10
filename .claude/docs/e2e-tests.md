# e2e tests

Each `e2e-tests/<name>.sh` runs the built binary against real or local servers.
`justfile` lists them (`e2e-test-<name>` recipes, `just e2e-tests` runs all in
parallel, some are OS-specific).

## When they run

Not in PR CI: `release-dry-run` in `.github/workflows/ci.yml` builds the
release packages and runs `just e2e-tests` on them (`if: github.event_name !=
'pull_request'`). For a PR that means the merge queue, so a PR that breaks one
stays green and is dequeued with a CI failure later, which also drops
auto-merge.

## Running locally

```sh
cargo build -p cargo-binstall
bash e2e-tests/run_tests.sh http-faults target/debug/cargo-binstall
```

`run_tests.sh` copies the binary to a temp dir and uses a fresh `CARGO_HOME`.
`crates/bin` needs a toolchain >= its `rust-version`; if the local stable is
older, `rustup toolchain install stable` (or the pinned version) first.

Scripts that serve the packages from a local HTTPS server
(`lib/https-server.sh`, needs python3) are quick to run while iterating:
`http-faults`, `target-arch`, `signing`, `unpack-limit`, `mirror`,
`per-bin-pkg-url`, `host-compat` (Linux) use a local manifest;
`shared-package` and `candidate-repos` still resolve crates on crates.io.
The rest hit crates.io / GitHub and may need `GITHUB_TOKEN` to avoid rate
limits. `artifactory-mirror` needs docker and only runs in CI.

## What they assert on

- **Log text.** Scripts grep cargo-binstall's output (e.g. `pkg-url-hint.sh`).
  Before changing a `debug!`/`info!`/`warn!` message, `grep -rn "<old text>" e2e-tests/`.
- **Request sequences.** `http-faults.sh` writes `routes.json`: canned responses
  per path, consumed one per request, so adding or dropping a request (e.g. a
  probe before the download) shifts them. `target-arch.sh` counts requests per
  path from the server log.

Update the scripts in the same PR as the change.
