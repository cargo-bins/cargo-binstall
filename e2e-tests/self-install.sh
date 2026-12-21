#!/bin/bash

set -euxo pipefail

"$1" --self-install

cargo binstall -vV
cargo install --list

# `cargo uninstall` fails if the recorded bins do not match the installed files.
cargo uninstall cargo-binstall
