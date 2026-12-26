#!/bin/bash

set -euxo pipefail

# Checks that binstall doesn't hold the manifest lock while resolving, only
# while installing, so concurrent runs (e.g. from cargo-update) don't queue
# behind each other's resolution. Ctrl-C must work while waiting for the lock.

if ! command -v flock >/dev/null; then
    echo "flock(1) not available, skipping"
    exit 0
fi

unset CARGO_INSTALL_ROOT

crates_toml="$CARGO_HOME/.crates.toml"
log="$(mktemp)"
fifo="$(mktemp -u)"
mkfifo "$fifo"

# Run interactively: binstall stops at the confirmation prompt once resolution
# is done, which is where the lock must be free.
start() {
    # Empty the log before opening the fifo, which waits for `exec` below, so
    # that `wait_for` never sees the output of the previous run.
    "$1" binstall --disable-telemetry cargo-binstall@0.20.1 >"$log" 2>&1 <"$fifo" &
    pid="$!"
    exec 8>"$fifo"
}

wait_for() {
    for _ in $(seq 1200); do
        if grep -q "$1" "$log"; then
            return 0
        fi
        if ! kill -0 "$pid" 2>/dev/null; then
            break
        fi
        sleep 0.1
    done
    cat "$log"
    grep -q "$1" "$log"
}

# Take the lock as another process about to install would, so that binstall has
# to wait for us before installing.
wait_with_lock_held() {
    wait_for "Do you wish to continue"
    exec 9>>"$crates_toml"
    flock -n 9
    echo yes >&8
    wait_for "Blocking waiting for file lock"
}

start "$1"
wait_with_lock_held
kill -INT "$pid"
for _ in $(seq 100); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
done
if kill -0 "$pid" 2>/dev/null; then
    cat "$log"
    echo "binstall can't be cancelled while waiting for the manifest lock"
    exit 1
fi
wait "$pid" && exit 1
exec 8>&- 9>&-
grep -q "Installation cancelled" "$log"
[ ! -e "$CARGO_HOME/bin/cargo-binstall" ]

start "$1"
wait_with_lock_held
if grep -q "Installing binaries" "$log"; then
    cat "$log"
    echo "binstall installed while another process held the manifest lock"
    exit 1
fi

flock -u 9
exec 9>&-

wait "$pid"
exec 8>&-
cat "$log"

grep -q "Installing binaries" "$log"
cargo-binstall --help >/dev/null
grep -q "cargo-binstall 0.20.1" "$crates_toml"
