#!/bin/bash

set -euxo pipefail

# A file only the version before had, such as of `--versioned` or an alias.
echo old > "$CARGO_HOME/bin/cargo-binstall-old"
cat > "$CARGO_HOME/.crates.toml" <<EOF
[v1]
"cargo-binstall 0.1.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-binstall-old"]
EOF

"$1" --self-install
[ ! -e "$CARGO_HOME/bin/cargo-binstall-old" ]

cargo binstall -vV
cargo install --list

# `cargo uninstall` fails if the recorded bins do not match the installed files.
cargo uninstall cargo-binstall
