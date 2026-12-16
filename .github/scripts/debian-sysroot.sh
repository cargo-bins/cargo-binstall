#!/bin/bash
# Unpack a Debian 12 (glibc 2.36) sysroot for the Rust gnu target $1 into $2,
# for the release builds that link against it (JUST_GLIBC_SYSROOT in the
# justfile). apt in a Debian container downloads and verifies the packages;
# they are only unpacked, nothing runs for the target architecture.

set -euxo pipefail

target="$1"
out="$2"

case "$target" in
    x86_64-unknown-linux-gnu) arch=amd64 ;;
    aarch64-unknown-linux-gnu) arch=arm64 ;;
    armv7-unknown-linux-gnueabihf) arch=armhf ;;
    *)
        echo "No Debian architecture for $target" >&2
        exit 1
        ;;
esac

mkdir -p "$out"
docker run --rm -v "$(realpath "$out"):/out" -e arch="$arch" debian:bookworm sh -euxc '
    dpkg --add-architecture "$arch"
    apt-get update -qq
    cd /tmp
    apt-get download libc6:$arch libc6-dev:$arch linux-libc-dev:$arch libgcc-12-dev:$arch libgcc-s1:$arch
    for deb in *.deb; do dpkg-deb -x "$deb" /out; done
    chown -R "$(stat -c %u:%g /out)" /out
'

# Make absolute symlinks (e.g. libm.so -> /lib/...) relative, so that they
# point into the sysroot rather than at the host's files.
find "$out" -type l -lname '/*' | while read -r link; do
    ln -sfn "$(realpath -m --relative-to="$(dirname "$link")" "$out$(readlink "$link")")" "$link"
done
