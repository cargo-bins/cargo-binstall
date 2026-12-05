#!/bin/bash

set -euxo pipefail

# `--mirror`, `BINSTALL_MIRRORS` and binstall.toml's `[mirrors]`: a package
# on github.com is installed from a local mirror of it, which wants basic
# auth, without asking anything else. The credentials are in the mirror's
# url, or else taken from a cargo registry on the same host or from netrc.

# shellcheck disable=SC1091
source lib/https-server.sh

# So that the test can check the mirror's credentials.
export HTTPS_SERVER_LOG_AUTH=1

serve_dir="$(mktemp -d 2>/dev/null || mktemp -d -t 'mirror')"
release_path="gh/cargo-bins/mirror-e2e-test/releases/download/v0.1.0"
mkdir -p "$serve_dir/$release_path"
cp signing/signing-test.tar "$serve_dir/$release_path/signing-test.tar"

# The first request for each of these is refused, as by a mirror that
# doesn't take the credentials sent to it.
routes="$(mktemp 2>/dev/null || mktemp -t 'mirror')"
cat >"$routes" <<JSON
{
  "/$release_path/signing-test.tar": [{"status": 401}],
  "/$release_path/signing-test.tgz": [{"status": 401}],
  "/$release_path/signing-test.tar.gz": [{"status": 401}]
}
JSON
start_https_server "$serve_dir" "$routes"

pkg_url="https://github.com/cargo-bins/mirror-e2e-test/releases/download/v0.1.0/signing-test.tar"
# user `us`, password `p@ss`
mirror="https://github.com/=${HTTPS_SERVER_URL/https:\/\//https://us:p%40ss@}/gh/"
# base64("us:p@ss")
auth="Authorization: Basic dXM6cEBzcw=="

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
    # Everything was asked from the mirror, with its credentials. A request
    # sent elsewhere fails at the closed port, and binstall goes on without
    # it, so it shows up as a missing line.
    diff <(LC_ALL=C sort "$HTTPS_SERVER_LOG") - <<LOG
GET /$release_path/signing-test.tar $auth
LOG
}

# A 401 from the mirror stops the install there, saying why, rather than
# reading as a missing package that other urls are tried for.
fails_with_401() {
    : >"$HTTPS_SERVER_LOG"
    if output="$(HTTPS_PROXY=http://127.0.0.1:9 GITHUB_TOKEN=ghp_e2eMirrorTestTokenNotSent "$1" binstall --force \
        --manifest-path manifests/signing-Cargo.toml --no-confirm \
        --strategies crate-meta-data --skip-signatures --targets "$target" \
        --mirror "$mirror" "${@:2}" signing-test 2>&1)"; then
        echo "Installed though the mirror answered 401"
        exit 1
    fi
    echo "$output"
    grep -E 'checking fetcher GhCrateMeta: .*the mirror answered 401 Unauthorized for .*: it rejected the credentials sent to it' <<<"$output"
}
fails_with_401 "$1" --pkg-url "$pkg_url"
diff "$HTTPS_SERVER_LOG" - <<LOG
GET /$release_path/signing-test.tar $auth
LOG

install "$1" --mirror "$mirror"

BINSTALL_MIRRORS="$mirror" install "$1"

settings="$serve_dir/binstall.toml"
cat >"$settings" <<TOML
[mirrors]
"https://github.com/" = "${mirror#https://github.com/=}"
TOML
install "$1" --settings "$settings"

# A mirror without credentials in its url: they come from netrc, ...
mirror="https://github.com/=$HTTPS_SERVER_URL/gh/"
netrc="$serve_dir/netrc"
printf 'machine localhost\n  login us\n  password p@ss\n' >"$netrc"
if command -v cygpath >/dev/null 2>&1; then
    netrc="$(cygpath -w "$netrc")"
fi
NETRC="$netrc" install "$1" --mirror "$mirror"

# ... or from a cargo registry on the same host, before netrc.
cat >>"$CARGO_HOME/config.toml" <<TOML
[registries.e2e-mirror-host]
index = "sparse+$HTTPS_SERVER_URL/index/"
TOML
cat >>"$CARGO_HOME/credentials.toml" <<'TOML'
[registries.e2e-mirror-host]
token = "Bearer e2e-registry-token"
TOML
auth="Authorization: Bearer e2e-registry-token"
NETRC="$netrc" install "$1" --mirror "$mirror"

# A 401 with several candidates, which are checked at once, here with the
# registry token from above. Last, since a request already sent may still be
# logged after binstall exits.
fails_with_401 "$1" --pkg-url "${pkg_url%.tar}{ archive-suffix }" --pkg-fmt tgz
# Which of them were asked depends on timing, but nothing else was.
if grep -vxF \
    -e "GET /gh/cargo-bins/mirror-e2e-test/releases/expanded_assets/v0.1.0 $auth" \
    -e "GET /$release_path/signing-test.tgz $auth" \
    -e "GET /$release_path/signing-test.tar.gz $auth" \
    "$HTTPS_SERVER_LOG"; then
    exit 1
fi
