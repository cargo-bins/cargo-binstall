#!/usr/bin/env bash
# Linker for macOS release builds (see rust-lld in the justfile): runs cc
# (on Linux clang, with the SDK in SDKROOT) with rustup's ld64.lld, adapting
# two things rustc does for ELF lld.
#
# - `-C linker-plugin-lto` passes `-plugin-opt=O2` and `-plugin-opt=mcpu=CPU`
#   through `-Wl,`; ld64.lld only knows `--lto-O2` and `-mcpu CPU`.
# - ld64.lld deletes the objects its LTO wrote once the link is done, but
#   dsymutil, which rustc runs after the link, reads the debug info from
#   them. `-object_path_lto` keeps them in a directory next to the output.
set -euo pipefail

# rustc puts its tools directory (with rust-lld) first in the linker's PATH.
lld="$(dirname "$(command -v rust-lld)")/gcc-ld/ld64.lld"

args=()
out=
prev=
for arg in "$@"; do
    if [ "$prev" = -o ]; then out="$arg"; fi
    prev="$arg"
    case "$arg" in
        -Wl,*-plugin-opt=*)
            IFS=, read -ra parts <<< "${arg#-Wl,}"
            wl=()
            for part in "${parts[@]}"; do
                case "$part" in
                    -plugin-opt=mcpu=*) wl+=(-mcpu "${part#-plugin-opt=mcpu=}") ;;
                    -plugin-opt=O*) wl+=("--lto-${part#-plugin-opt=}") ;;
                    *) wl+=("$part") ;;
                esac
            done
            arg="-Wl,$(IFS=,; echo "${wl[*]}")"
            ;;
    esac
    args+=("$arg")
done

if [ "$(uname)" = Darwin ]; then
    cc=(cc)
else
    # rustc passes -arch, which only an Apple --target takes. For a linker as
    # old as clang assumes, it leaves out the SDK version, which lld needs.
    cc=(clang --target=arm64-apple-darwin -mlinker-version=1000)
fi

exec "${cc[@]}" --ld-path="$lld" "${args[@]}" -Xlinker -object_path_lto -Xlinker "$out.lto"
