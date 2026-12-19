#!/bin/bash
# Unpack a Debian 12 (glibc 2.36) sysroot for the Rust gnu target $1 into $2,
# for the `-glibc2.36` release packages that link against it with RELR
# (JUST_GLIBC_SYSROOT and JUST_GLIBC_RELR in the justfile). apt in a Debian
# container downloads and verifies the packages; they are only unpacked,
# nothing runs for the target architecture.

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
# Everything runs in the container, as root: dpkg-deb -x makes the files
# root's, so they are given to the caller's user at the end.
docker run --rm -v "$(realpath "$out"):/out" -e arch="$arch" -e owner="$(id -u):$(id -g)" \
    debian:bookworm bash -euxo pipefail -c '
    dpkg --add-architecture "$arch"
    apt-get update -qq
    cd /tmp
    apt-get download "libc6:$arch" "libc6-dev:$arch" "linux-libc-dev:$arch" "libgcc-12-dev:$arch" "libgcc-s1:$arch"
    # apt takes the newest bookworm point release, so log what went in.
    for deb in *.deb; do
        dpkg-deb -f "$deb" Package Version
        dpkg-deb -x "$deb" /out
    done
    # Make absolute symlinks (e.g. libm.so -> /lib/...) relative, so that
    # they point into the sysroot rather than at the host.
    find /out -type l -lname "/*" | while read -r link; do
        ln -sfn "$(realpath -ms --relative-to="$(dirname "$link")" "/out$(readlink "$link")")" "$link"
    done
    chown -R "$owner" /out
'
