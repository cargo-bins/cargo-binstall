#!/bin/bash

set -euxo pipefail

# Checks that Ctrl-C ends binstall while the file system blocks one of its
# threads, here as nothing is ever written to a fifo.

if [ "${OS:-}" = Windows_NT ]; then
    echo "No fifos on Windows, skipping"
    exit 0
fi

dir="$(mktemp -d)"
log="$dir/log"
mkfifo "$dir/Cargo.toml"

"$1" binstall --disable-telemetry --no-confirm --manifest-path "$dir" hexyl >"$log" 2>&1 &
pid="$!"

# Opening it to write waits for binstall to open it, and then binstall waits
# for the content.
exec 8>"$dir/Cargo.toml"
# It may only be about to handle signals.
sleep 3
kill -INT "$pid"

for _ in $(seq 600); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
done
if kill -9 "$pid" 2>/dev/null; then
    cat "$log"
    echo "Ctrl-C didn't end binstall while it was blocked"
    exit 1
fi
wait "$pid" && exit 1
cat "$log"
grep -q "Installation cancelled" "$log"
