#!/bin/bash

set -euxo pipefail

# Checks that a dry run resolves the crate, but creates nothing in CARGO_HOME
# (only a git index would be kept there, in the cache shared with cargo).

unset CARGO_INSTALL_ROOT
CARGO_HOME="$CARGO_HOME/missing"
export CARGO_HOME

# Without --no-confirm or --disable-telemetry: a dry run has nothing to ask.
output="$("$1" binstall --dry-run cargo-binstall@0.20.1 2>&1 </dev/null)"
echo "$output"

grep -F "This will install the following binaries" <<<"$output"
grep -F "Dry-run: Not proceeding to install" <<<"$output"

if [ -e "$CARGO_HOME" ]; then
    find "$CARGO_HOME"
    echo "the dry run created $CARGO_HOME"
    exit 1
fi
