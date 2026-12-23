#!/bin/bash
# Download Microsoft's C runtime and Windows SDK for the Rust msvc target $1
# into $2, to build the Windows releases on Linux, and print the variables
# that clang-cl, llvm-rc (INCLUDE) and lld-link (LIB) find them with.
#
# xwin downloads them from Microsoft, with the hashes from the manifest of
# Visual Studio 2022, and accepts the license of its Build Tools.

set -euo pipefail

arch="${1%%-*}"
out="$(realpath -m "$2")"

cd "$(mktemp -d)"
xwin="xwin-0.10.0-x86_64-unknown-linux-musl"
curl --fail --silent --show-error --location --retry 3 -O "https://github.com/Jake-Shadle/xwin/releases/download/0.10.0/$xwin.tar.gz"
echo "d870eb4b2f390878af6da1ccd3cf321d22fcb72720984853b4be732ae597fc88  $xwin.tar.gz" | sha256sum --check --strict >&2
tar xzf "$xwin.tar.gz"
"$xwin/xwin" --accept-license --http-retry 3 --cache-dir cache --arch "$arch" splat --output "$out" >&2

echo "INCLUDE=$out/crt/include;$out/sdk/include/ucrt;$out/sdk/include/um;$out/sdk/include/shared"
echo "LIB=$out/crt/lib/$arch;$out/sdk/lib/ucrt/$arch;$out/sdk/lib/um/$arch"
