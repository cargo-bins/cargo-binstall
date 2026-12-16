#!/bin/bash
# Unpack a CentOS 7 (glibc 2.17) sysroot for the Rust gnu target $1 into $2,
# for the release builds that link against it (JUST_GLIBC_SYSROOT in the
# justfile): glibc, the kernel headers, and gcc's crt files and libgcc. The
# packages are only unpacked, nothing in them runs. CentOS 7 is frozen, so the
# hashes never change.

set -euxo pipefail

target="$1"
out="$(realpath -m "$2")"

case "$target" in
    x86_64-unknown-linux-gnu)
        repo=7.9.2009/os/x86_64
        packages='
186d9bdbb568d08c4d8b2f9a2c0fce952c2ac80ef5989806116df61c7cbc5a22 gcc-4.8.5-44.el7.x86_64.rpm
49eb081de1ddd13f5440abdbb3b42cdd01d11b74d624793ae1b80a1cf432551b glibc-2.17-317.el7.x86_64.rpm
57e04523b12c9aa5a0632cbfa2ff13e33f1ecec5e6bd0b609a77d9c24cebf8c4 glibc-devel-2.17-317.el7.x86_64.rpm
b7e4e19b362cbd73e09e6ee5eff3d70dbeb7cc2c702a927b8f646f324d4ec4a3 glibc-headers-2.17-317.el7.x86_64.rpm
81b4e4f401d2402736ceba4627eaafd5b615c2cc45aa4d4f941ea79562045139 kernel-headers-3.10.0-1160.el7.x86_64.rpm
cb1967fba485ad3da345e33018c0e8b367359f251c6b1a8847a4976579d74ffa libgcc-4.8.5-44.el7.x86_64.rpm
'
        ;;
    aarch64-unknown-linux-gnu)
        repo=altarch/7.9.2009/os/aarch64
        packages='
432c6aabbe21d3885e341ec137e3110424179e142295d49e5693bf3c87cff9cd gcc-4.8.5-44.el7.aarch64.rpm
ca1976545bcd4a6c099f1b3e2505469083b6bb4901d2517275a8da4138c0b21a glibc-2.17-317.el7.aarch64.rpm
458738f7b415fb73473725b6bef340234954e4eb00731cbf8aa1afad5ccd12f6 glibc-devel-2.17-317.el7.aarch64.rpm
58a5802d026435b36d7080ea4943868a82fc41642a2b0e475239bd6aaa5882cd glibc-headers-2.17-317.el7.aarch64.rpm
56fffc40800cd7c30830009c860f04c8dba1110a6271efd804a0bb01e0bdf8a4 kernel-headers-4.18.0-193.28.1.el7.aarch64.rpm
4f44c5be70ed9d8d74c2a616cde92a842b15eefaccd766959e5fbd7fbe965d2d libgcc-4.8.5-44.el7.aarch64.rpm
'
        ;;
    armv7-unknown-linux-gnueabihf)
        repo=altarch/7.9.2009/os/armhfp
        packages='
3fabb14a6c60cd9d9abde2113bdb063db35dba78ee3c32802f4d96ba6c19245d gcc-4.8.5-44.el7.armv7hl.rpm
3afdc0753e258ceaf027b7a49451d8cc14ca7049e5495fcf9fb5d280aaa762e1 glibc-2.17-317.el7.armv7hl.rpm
f4e25e455b16ca37f3a745ab36c713596600a7b96c072018996ec4d8e9c93035 glibc-devel-2.17-317.el7.armv7hl.rpm
cf5777a6c8fee972845ae7f7871c7b0f294e3c4fae72f1336814199a1248a50e glibc-headers-2.17-317.el7.armv7hl.rpm
d0ce04e3313a7297e2ce09ccd729fd9849625bcfd27624f47de38818622cc61a kernel-headers-5.4.28-200.el7.armv7hl.rpm
2e39a181528c1bf87cfd8415e0957fd6a2f59841f9323771fea7a3cf3952adeb libgcc-4.8.5-44.el7.armv7hl.rpm
'
        ;;
    *)
        echo "No CentOS 7 sysroot for $target" >&2
        exit 1
        ;;
esac

mkdir -p "$out"
cd "$(mktemp -d)"
while read -r sha256 rpm; do
    [ -n "$rpm" ] || continue
    curl --fail --silent --show-error --location --retry 3 -O "https://vault.centos.org/$repo/Packages/$rpm"
    echo "$sha256  $rpm" | sha256sum --check --strict
    rpm2cpio "$rpm" | (cd "$out" && cpio --extract --make-directories --preserve-modification-time --no-absolute-filenames --quiet)
done <<< "$packages"

# Make absolute symlinks (e.g. lib64/libm.so -> /lib64/libm.so.6) relative,
# so that they point into the sysroot rather than at the host.
find "$out" -type l -lname '/*' | while read -r link; do
    ln -sfn "$(realpath -ms --relative-to="$(dirname "$link")" "$out$(readlink "$link")")" "$link"
done
