#!/bin/bash

set -euxo pipefail

# `--mirror`, `BINSTALL_MIRRORS` and binstall.toml's `[mirrors]`: a package
# on github.com is installed from a local mirror of it, which wants basic
# auth, without asking github.com or sending it the GitHub token.

# shellcheck disable=SC1091
source lib/https-server.sh

serve_dir="$(mktemp -d 2>/dev/null || mktemp -d -t 'mirror')"
release_path="gh/cargo-bins/mirror-e2e-test/releases/download/v0.1.0"
mkdir -p "$serve_dir/$release_path"
cp signing/signing-test.tar "$serve_dir/$release_path/signing-test.tar"

start_https_server "$serve_dir"

pkg_url="https://github.com/cargo-bins/mirror-e2e-test/releases/download/v0.1.0/signing-test.tar"
# user `us`, password `p@ss`
mirror="https://github.com/=${HTTPS_SERVER_URL/https:\/\//https://us:p%40ss@}/gh/"

# One target, so that the number of requests doesn't depend on how many
# targets the host has.
target="$("$1" -vV | sed -n 's/^build-target: //p')"

install() {
    : >"$HTTPS_SERVER_LOG"
    GITHUB_TOKEN=ghp_e2eMirrorTestTokenNotSent "$1" binstall --force \
        --manifest-path manifests/signing-Cargo.toml --no-confirm \
        --strategies crate-meta-data --skip-signatures --targets "$target" \
        --pkg-url "$pkg_url" "${@:2}" signing-test

    cat "$HTTPS_SERVER_LOG"
    # Downloaded from the mirror, with its credentials: base64("us:p@ss").
    grep -qE "^GET /$release_path/signing-test.tar .*Authorization: Basic dXM6cEBzcw==\$" \
        "$HTTPS_SERVER_LOG"
    # Never with the GitHub token.
    if grep -q ghp_e2eMirrorTestTokenNotSent "$HTTPS_SERVER_LOG"; then
        echo "The GitHub token was sent to the mirror"
        exit 1
    fi
}

install "$1" --mirror "$mirror"

BINSTALL_MIRRORS="$mirror" install "$1"

settings="$serve_dir/binstall.toml"
cat >"$settings" <<TOML
[mirrors]
"https://github.com/" = "${mirror#https://github.com/=}"
TOML
install "$1" --settings "$settings"

# The credentials are written back as they were.
grep -qF 'us:p%40ss@' "$settings"
