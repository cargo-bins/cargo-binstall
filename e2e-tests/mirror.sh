#!/bin/bash

set -euxo pipefail

# `--mirror`, `BINSTALL_MIRRORS` and binstall.toml's `[mirrors]`: a package
# on github.com is installed from a local mirror of it, which wants basic
# auth, without asking anything else.

# shellcheck disable=SC1091
source lib/https-server.sh

# So that the test can check the mirror's credentials.
export HTTPS_SERVER_LOG_AUTH=1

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
    # Anything but the mirror, which is in NO_PROXY, goes to a closed port.
    # A fake token keeps CI's real one out of this log, which has `Authorization`.
    HTTPS_PROXY=http://127.0.0.1:9 GITHUB_TOKEN=ghp_e2eMirrorTestTokenNotSent "$1" binstall --force \
        --manifest-path manifests/signing-Cargo.toml --no-confirm \
        --strategies crate-meta-data --skip-signatures --targets "$target" \
        --pkg-url "$pkg_url" "${@:2}" signing-test

    cat "$HTTPS_SERVER_LOG"
    # Everything was asked from the mirror, with its credentials:
    # base64("us:p@ss"). A request sent elsewhere fails at the closed port,
    # and binstall goes on without it, so it shows up as a missing line.
    auth="Authorization: Basic dXM6cEBzcw=="
    diff <(LC_ALL=C sort "$HTTPS_SERVER_LOG") - <<LOG
GET /$release_path/signing-test.tar $auth
HEAD /gh/cargo-bins/mirror-e2e-test $auth
HEAD /gh/cargo-bins/mirror-e2e-test/ $auth
LOG
}

install "$1" --mirror "$mirror"

BINSTALL_MIRRORS="$mirror" install "$1"

settings="$serve_dir/binstall.toml"
cat >"$settings" <<TOML
[mirrors]
"https://github.com/" = "${mirror#https://github.com/=}"
TOML
install "$1" --settings "$settings"
