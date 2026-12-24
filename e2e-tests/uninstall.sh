#!/bin/bash

set -euxo pipefail

if [ "$OSTYPE" = "cygwin" ] || [ "$OSTYPE" = "msys" ]; then
    ext=.exe
else
    ext=""
fi

# Copy it to bin to test use of env var `CARGO`
cp "$1" "$CARGO_HOME/bin/"

cargo binstall --no-confirm cargo-watch@8.4.0
cargo uninstall cargo-watch

# `--uninstall` does the same without cargo, aliases included.
cargo binstall --no-confirm --disable-strategies compile --aliases cargo-watch:cw cargo-watch@8.4.0

cargo binstall --uninstall --dry-run cargo-watch
test -e "$CARGO_HOME/bin/cargo-watch$ext"

cargo binstall --uninstall cargo-watch@8.4.0
test ! -e "$CARGO_HOME/bin/cargo-watch$ext"
test ! -e "$CARGO_HOME/bin/cw$ext"
cargo binstall --list | grep "No installed crates found."
if cargo install --list | grep cargo-watch; then
    echo "cargo still lists cargo-watch after --uninstall"
    exit 1
fi

# A package whose binaries were deleted by hand can still be uninstalled.
cargo binstall --no-confirm --disable-strategies compile cargo-watch@8.4.0
rm "$CARGO_HOME/bin/cargo-watch$ext"
cargo binstall --uninstall cargo-watch
cargo binstall --list | grep "No installed crates found."

# A package that is not installed is an error.
if cargo binstall --uninstall cargo-watch; then
    echo "Expected uninstalling a package that is not installed to fail"
    exit 1
fi

# Packages recorded by hand, as cargo would record them.
record() {
    echo "\"$1 $2 (registry+https://github.com/rust-lang/crates.io-index)\" = [$3]" >> "$CARGO_HOME/.crates.toml"
}
printf '[v1]\n' > "$CARGO_HOME/.crates.toml"
for bin in shared aa-only bb-only broken dd1 dd2; do
    echo "$bin" > "$CARGO_HOME/bin/$bin$ext"
done
# Installing over another package's binary leaves it in both records.
record aa 1.0.0 "\"shared$ext\", \"aa-only$ext\""
record bb 1.0.0 "\"shared$ext\", \"bb-only$ext\""
# A binary that can't be removed: a dir.
rm "$CARGO_HOME/bin/broken$ext"
mkdir "$CARGO_HOME/bin/broken$ext"
record cc 1.0.0 "\"broken$ext\""
# cargo records a package once per version if they install different binaries.
record dd 1.0.0 "\"dd1$ext\""
record dd 2.0.0 "\"dd2$ext\""

# A binary that another package records too is kept.
cargo binstall --uninstall aa
test ! -e "$CARGO_HOME/bin/aa-only$ext"
test -e "$CARGO_HOME/bin/shared$ext"

# Packages that can be uninstalled are, those that can't stay recorded.
if cargo binstall --uninstall bb cc; then
    echo "Expected uninstalling cc, whose binary can't be removed, to fail"
    exit 1
fi
test ! -e "$CARGO_HOME/bin/shared$ext"
test ! -e "$CARGO_HOME/bin/bb-only$ext"
list="$(cargo binstall --list --json-output)"
echo "$list" | grep '"name": "cc"'
if echo "$list" | grep '"name": "bb"'; then
    echo "bb is still recorded after uninstalling it"
    exit 1
fi

# Which version of dd is meant is ambiguous.
if cargo binstall --uninstall dd; then
    echo "Expected uninstalling dd, recorded in two versions, to fail"
    exit 1
fi
cargo binstall --list --json-output | grep '"name": "dd"'
test -e "$CARGO_HOME/bin/dd1$ext"
test -e "$CARGO_HOME/bin/dd2$ext"

printf '[v1]\n' > "$CARGO_HOME/.crates.toml"
rmdir "$CARGO_HOME/bin/broken$ext"
rm "$CARGO_HOME/bin/dd1$ext" "$CARGO_HOME/bin/dd2$ext"

# cargo-binstall can uninstall itself, even on Windows where a running
# executable cannot be deleted.
self_install_dir="$(mktemp -d 2>/dev/null || mktemp -d -t 'self-install')"
cp "$1" "$self_install_dir/"
"$self_install_dir/$(basename "$1")" --self-install

"$CARGO_HOME/bin/cargo-binstall$ext" --uninstall cargo-binstall
# On Windows it is moved aside, out of the bin dir, as it is running.
test ! -e "$CARGO_HOME/bin/cargo-binstall$ext"

"$1" binstall --list | grep "No installed crates found."
