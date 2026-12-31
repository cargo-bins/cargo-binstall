#!/bin/bash

set -euxo pipefail

# Install binaries using `--manifest-path`
# Also test default github template
"$1" binstall --force --manifest-path "manifests/github-test-Cargo.toml" --no-confirm cargo-binstall

# Test that the installed binaries can be run
cargo binstall --help >/dev/null

cargo_binstall_version="$(cargo binstall -V)"
echo "$cargo_binstall_version"

[ "$cargo_binstall_version" = "cargo-binstall 0.12.0" ]

cat "$CARGO_HOME/.crates.toml"
# The source is the absolute path of the directory, as for `cargo install --path`.
grep -E '^"cargo-binstall 0\.12\.0 \(path\+file:///.+/e2e-tests/manifests\)"' <"$CARGO_HOME/.crates.toml"

# Test default github template with a `{ name }-v{ version }` tag,
# as release-plz and cargo-release make in a workspace.
"$1" binstall --force --manifest-path "manifests/github-name-tag-test-Cargo.toml" --no-confirm --strategies crate-meta-data release-plz

release_plz_version="$(release-plz --version)"
echo "$release_plz_version"

[ "$release_plz_version" = "release-plz 0.4.3" ]

# Test default github template with packages named after the binary rather
# than the crate, which are looked for before QuickInstall.
output="$("$1" binstall --force --manifest-path "manifests/bin-named-package-test-Cargo.toml" --no-confirm --log-level debug bin-named-package-test 2>&1)"
if grep -F cargo-quickinstall <<<"$output"; then
    echo "QuickInstall was tried before the package named after the binary"
    exit 1
fi
grep -F "releases/download/v0.12.0/cargo-binstall-" <<<"$output"

cargo_binstall_version="$(cargo binstall -V)"
echo "$cargo_binstall_version"

[ "$cargo_binstall_version" = "cargo-binstall 0.12.0" ]
grep -E '^"bin-named-package-test 0\.12\.0 \(path\+file:///.+/e2e-tests/manifests\)"' <"$CARGO_HOME/.crates.toml"

# Test that `--manifest-path` can handle relative path without parent well
exe="$(realpath "$1")"
cd manifests
"$exe" binstall --force --manifest-path github-test-Cargo.toml --no-confirm cargo-binstall

cargo_binstall_version="$(cargo binstall -V)"
echo "$cargo_binstall_version"

[ "$cargo_binstall_version" = "cargo-binstall 0.12.0" ]
grep -E '^"cargo-binstall 0\.12\.0 \(path\+file:///.+/e2e-tests/manifests\)"' <"$CARGO_HOME/.crates.toml"
cd ..

# Building from source builds the crate at that path, here a member of a
# workspace, not the one with the same name in the registry.
output="$("$exe" binstall --force --dry-run --strategies compile --manifest-path manifests/workspace --no-confirm cargo-watch 2>&1)"
echo "$output"
# The command may be another cargo, e.g. `cargo-zigbuild` in CI.
grep -E ' install cargo-watch --path manifests/workspace.crates' <<<"$output"

# But Cargo only builds from a file named Cargo.toml.
output="$("$exe" binstall --force --dry-run --strategies compile --manifest-path manifests/github-test-Cargo.toml --no-confirm cargo-binstall 2>&1)"
echo "$output"
grep -F ' install cargo-binstall --version 0.12.0' <<<"$output"
grep -F 'cargo-binstall v0.12.0 is built from the registry' <<<"$output"

# And an exact version wins over the one at that path.
output="$("$exe" binstall --force --dry-run --strategies compile --manifest-path manifests/workspace --no-confirm cargo-watch@8.3.0 2>&1)"
echo "$output"
grep -F ' install cargo-watch --version 8.3.0' <<<"$output"
grep -F 'cargo-watch v8.3.0 is built from the registry' <<<"$output"
