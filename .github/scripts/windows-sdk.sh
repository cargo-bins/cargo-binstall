#!/bin/bash
# Download Microsoft's C runtime and Windows SDK for the Rust msvc target $1
# into $2, to build the Windows releases on Linux, and print the variables
# that clang-cl, llvm-rc (INCLUDE) and lld-link (LIB) find them with.
#
# xwin (which must be in PATH) downloads them from Microsoft, with the hashes
# from the manifest of Visual Studio 2022, and accepts the license of its
# Build Tools.

set -euo pipefail

arch="${1%%-*}"
out="$(realpath -m "$2")"

xwin --accept-license --http-retry 3 --cache-dir "$(mktemp -d)" --arch "$arch" splat --output "$out" >&2

echo "INCLUDE=$out/crt/include;$out/sdk/include/ucrt;$out/sdk/include/um;$out/sdk/include/shared"
echo "LIB=$out/crt/lib/$arch;$out/sdk/lib/ucrt/$arch;$out/sdk/lib/um/$arch"
