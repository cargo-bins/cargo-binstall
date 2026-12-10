#!/bin/bash

set -euxo pipefail

# shellcheck disable=SC1091
source lib/https-server.sh

python="$(command -v python3 || command -v python)"

# 64 MiB of compressed zeros, about 64 KiB on the wire: over the 16 MiB cap
# set below, well under the default one.
serve_dir="$(mktemp -d 2>/dev/null || mktemp -d -t 'unpack-limit-serve')"
"$python" lib/make-bomb.py "$serve_dir" bomb $((64 << 20))
ls -l "$serve_dir"

start_https_server "$serve_dir"

root="$(mktemp -d 2>/dev/null || mktemp -d -t 'unpack-limit-root')"
log="$(mktemp)"

# install EXE FILE ARGS...: install from FILE, in the format its extension
# names.
install() {
    "$1" binstall "${@:3}" --force --manifest-path manifests/unpack-limit-Cargo.toml \
        --no-confirm --disable-strategies compile --strategies crate-meta-data \
        --root "$root" --pkg-url "$HTTPS_SERVER_URL/$2" --pkg-fmt "${2##*.}" \
        unpack-limit-test
}

# expect_bomb EXE FILE ARGS...: installing must fail on the unpack limit and
# leave nothing behind.
expect_bomb() {
    set +e
    install "$@" 2>&1 | tee "$log"
    exit_code="${PIPESTATUS[0]}"
    set -e

    if [ "$exit_code" = 0 ]; then
        echo "Expected installing $2 with ${*:3} to fail"
        exit 1
    fi
    grep -F "possible decompression bomb" "$log"

    if compgen -G "$root/bin/unpack-limit-test*" || compgen -G "$root/cargo-binstall*"; then
        echo "$2 was installed or left files behind"
        exit 1
    fi
}

for ext in gz zip tgz; do
    expect_bomb "$1" "bomb.$ext" --max-unpack-size 16MiB
    BINSTALL_MAX_UNPACK_SIZE=16MiB expect_bomb "$1" "bomb.$ext"

    # Under the default cap.
    install "$1" "bomb.$ext"
    ls "$root/bin/unpack-limit-test"*
    if compgen -G "$root/cargo-binstall*"; then
        echo "Installing $ext left files behind"
        exit 1
    fi
    rm -rf "${root:?}"/*

    # `--no-cleanup` keeps the extracted package.
    install "$1" "bomb.$ext" --no-cleanup
    find "$root"/cargo-binstall* -type f | grep .
    rm -rf "${root:?}"/*
done
