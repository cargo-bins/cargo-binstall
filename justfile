# input variables
ci := env_var_or_default("CI", "")
for-release := env_var_or_default("JUST_FOR_RELEASE", "")
use-cross := env_var_or_default("JUST_USE_CROSS", "")
use-cargo-zigbuild  := env_var_or_default("JUST_USE_CARGO_ZIGBUILD", "")
extra-build-args := env_var_or_default("JUST_EXTRA_BUILD_ARGS", "")
extra-features := env_var_or_default("JUST_EXTRA_FEATURES", "")
default-features := env_var_or_default("JUST_DEFAULT_FEATURES", "")
override-features := env_var_or_default("JUST_OVERRIDE_FEATURES", "")
glibc-version := env_var_or_default("GLIBC_VERSION", "")
use-auditable := env_var_or_default("JUST_USE_AUDITABLE", "")
timings := env_var_or_default("JUST_TIMINGS", "")
build-std := env_var_or_default("JUST_BUILD_STD", "")
prebuilt-std := env_var_or_default("JUST_PREBUILT_STD", "")
enable-h3 := env_var_or_default("JUST_ENABLE_H3", "")
glibc-sysroot := env_var_or_default("JUST_GLIBC_SYSROOT", "")
cargo-nextest-additional-args := env_var_or_default("CARGO_NEXTEST_ADDITIONAL_ARGS", "")

export BINSTALL_LOG_LEVEL := if env_var_or_default("RUNNER_DEBUG", "0") == "1" { "debug" } else { "info" }
export BINSTALL_RATE_LIMIT := "30/1"

cargo := if use-cargo-zigbuild != "" { "cargo-zigbuild" } else if use-cross != "" { "cross" } else { "cargo" }
export CARGO := cargo

# target information
target-host := `rustc -vV | grep host: | cut -d ' ' -f 2`
target := env_var_or_default("CARGO_BUILD_TARGET", target-host)
target-os := if target =~ "-windows-" { "windows"
    } else if target =~ "darwin" { "macos"
    } else if target =~ "linux" { "linux"
    } else { "unknown" }
target-arch := if target =~ "x86_64" { "x64"
    } else if target =~ "i[56]86" { "x86"
    } else if target =~ "aarch64" { "arm64"
    } else if target =~ "armv7" { "arm32"
    } else { "unknown" }
target-libc := if target =~ "gnu" { "gnu"
    } else if target =~ "musl" { "musl"
    } else { "unknown" }

# build output location
output-ext := if target-os == "windows" { ".exe" } else { "" }
output-filename := "cargo-binstall" + output-ext
output-profile-folder := if for-release != "" { "release" } else { "debug" }
output-folder := "target" / target / output-profile-folder
output-path := output-folder / output-filename

# cargo compile options
cargo-profile := if for-release != "" { "release" } else { "dev" }


ci-or-no := if ci != "" { "ci" } else { "noci" }

# In release builds in CI, build the std library ourselves so it uses our
# compile profile, and optimise panic messages out with immediate abort.
nightly-buildstd := if build-std != "" {
    " -Z build-std=std,panic_abort -Z build-std-features=panic_immediate_abort"
} else if target == "x86_64h-apple-darwin" {
    " -Z build-std=std,panic_abort -Z build-std-features=panic_immediate_abort"
} else { "" }

# Release builds build std here, on stable rustc with `RUSTC_BOOTSTRAP=1`
# for `-Z build-std`, so that std gets our release profile (opt-level z,
# `panic = "abort"`, so no landing pads) instead of the prebuilt std's.
# Set JUST_PREBUILT_STD to build as before, with the prebuilt std (and on
# Linux and macOS with unwind tables), e.g. if a new rustc breaks build-std.
# RUSTC_BOOTSTRAP has two side effects: crates that probe the compiler
# (proc-macro2, anyhow, thiserror) use unstable APIs, and
# `cfg(target_feature)` lists unstable target features (on armv7,
# crypto-bigint then uses 64-bit words).
#
# Linux release builds also leave out unwind tables to save size: with
# `panic = "abort"` nothing unwinds. The prebuilt std keeps them in every
# function through LTO. Apple targets don't default to unwind tables, so on
# macOS building std is what removes them. Windows keeps them: its targets
# require them (SEH, stack walking), and rustc refuses to turn them off.
#
# What it costs on Linux and macOS: after a panic, RUST_BACKTRACE shows no
# frames (the stripped binaries show no names anyway, and std is built
# without its `backtrace` feature, see below); debuggers still unwind with
# the `.full` packages' debug info.
release-buildstd := if nightly-buildstd != "" { ""
    } else if prebuilt-std != "" { ""
    } else if (cargo-profile / target-os) =~ "^release/(linux|macos|windows)$" { "true"
    } else { "" }
no-unwind-tables := if target-os == "windows" { "" } else { release-buildstd }

# When std is built here, also:
# - build it with the optimize_for_size feature: smaller, slower code for
#   sorting and number formatting/parsing. The explicit feature list leaves
#   out std's default `backtrace` feature on Linux and macOS, so
#   RUST_BACKTRACE does nothing there. Windows keeps it: its unwind tables
#   stay anyway, and its symbolizer (dbghelp, which finds names in the
#   `.full` package's pdb) is part of Windows.
# - trim paths: std's source paths go back to `/rustc/<hash>/library`
#   (build-std otherwise embeds the builder's rustup path) and dependencies'
#   to `/cargo/registry/<hash>/..`, also in compiler diagnostics.
#   Set here and not in Cargo.toml, because cargo before 1.101 refuses to
#   build a workspace with this setting. Release builds need 1.101 for it,
#   unless JUST_PREBUILT_STD is set.
# JUST_PREBUILT_STD turns these off too.
std-features := if target-os == "windows" { "backtrace,optimize_for_size" } else { "optimize_for_size" }
cargo-buildstd := if release-buildstd != "" {
    " -Z build-std=std,panic_abort -Z build-std-features=" + std-features + " --config='profile.release.trim-paths=\"all\"'"
} else { nightly-buildstd }
rustc-unwind-tables := if no-unwind-tables != "" { " -C force-unwind-tables=no" } else { "" }
# Release builds link with rustup's rust-lld (see rust-lld below) instead
# of zig's linker (cargo-zigbuild), link.exe or Apple's ld, which can't read
# rustc's bitcode (zig's LLVM is older than rustc's). The C dependencies
# are compiled to bitcode too, except on aarch64 macOS (see cflags-lld and
# linker-plugin-lto):
# - gnu with JUST_GLIBC_SYSROOT (CI sets it to a CentOS 7 glibc 2.17 sysroot,
#   see .github/scripts/centos7-sysroot.sh).
# - musl with JUST_USE_CARGO_ZIGBUILD; rustup ships musl's crt objects,
#   libc.a and libunwind.a (link-self-contained). zig cc still compiles the
#   C dependencies.
# - windows, as lld-link (rust-lld -flavor link). clang-cl compiles the C
#   dependencies instead of cl.exe, and the MSVC libraries are the same as
#   link.exe's (on Linux, .github/scripts/windows-sdk.sh downloads them).
# - macos, as ld64.lld, through .github/scripts/macos-linker.sh. cc still drives
#   the link (SDK, libSystem) and compiles the C dependencies. On Linux that is
#   clang, with SDKROOT set to what .github/scripts/macos-sdk.sh writes.
# The binaries get smaller, mostly from:
# - rust-lld optimising rustc's fat-LTO bitcode once more
#   (`-C linker-plugin-lto`)
# - LLVM knobs tuned for size for that LTO (lld-mllvm below)
# - identical code folding (`--icf=safe`; on Windows rustc already passes
#   `/OPT:REF,ICF`)
# - on Linux, lld's `-O2` (string tail merging)
# Unlike the zig-linked binary, the gnu one needs libgcc_s.so.1 (std's
# backtrace), like any Rust gnu binary.
# Gnu needs clang and Windows clang-cl (18 is too old) on the build host.
glibc-sysroot-build := if glibc-sysroot == "" { ""
    } else if (cargo-profile / target-libc) != "release/gnu" { ""
    } else if no-unwind-tables == "" {
        error("JUST_GLIBC_SYSROOT needs the build-std release build without unwind tables: unset JUST_PREBUILT_STD and JUST_BUILD_STD (in CI, also drop the gnu sysroot step and build gnu with cargo-zigbuild again)")
    } else { "true" }
musl-lld-build := if (no-unwind-tables / target-libc / use-cargo-zigbuild) =~ "^true/musl/." { "true" } else { "" }
windows-lld-build := if (release-buildstd / target-os) == "true/windows" { "true" } else { "" }
macos-lld-build := if (no-unwind-tables / target-os) == "true/macos" { "true" } else { "" }
lld-build := if (glibc-sysroot-build + musl-lld-build + windows-lld-build + macos-lld-build) != "" { "true" } else { "" }

# zig links x86_64, aarch64 and armv7 musl binaries as static non-PIE
# executables (ET_EXEC) even though rustc compiles position-independent
# code, so they never had ASLR. Compile them for that directly: pointers in
# constant data then need no relocations, and `.data.rel.ro` becomes plain
# `.rodata`; on x86_64, rust-lld would otherwise link a static PIE. zig
# links riscv64 as a static PIE, but rustc can't (its riscv64gc musl target
# has no static-PIE support) and defaults it to dynamic linking, so riscv64
# now loses ASLR like the others.
rustc-musl-static := if musl-lld-build != "" { " -C relocation-model=static -C target-feature=+crt-static" } else { "" }

# JUST_GLIBC_RELR, with a glibc 2.36 sysroot (CI: .github/scripts/debian-sysroot.sh),
# packs relative relocations as RELR (`-z pack-relative-relocs`), which is
# smaller than the glibc 2.17 build.
# lld then makes the binary need GLIBC_ABI_DT_RELR, i.e. glibc 2.36, so it
# ships as a separate `-glibc2.36` package that binstall 1.32+ picks only on
# hosts whose glibc has GLIBC_ABI_DT_RELR (see crates/bin/Cargo.toml).
glibc-relr := env_var_or_default("JUST_GLIBC_RELR", "")
package-suffix := if glibc-relr != "" { "-glibc2.36" } else { "" }

# C dependencies (aws-lc, zstd, liblzma) leave out unwind tables too:
# nothing unwinds through them, and their `.debug_frame` stays in the debug
# info. Not on Windows: its x64 and arm64 ABIs require unwind info
# (`.pdata`/`.xdata`) for SEH and stack walking, for C as for Rust (see
# no-unwind-tables).
# A CFLAGS_<target_with_underscores> (and with JUST_GLIBC_SYSROOT or on
# Windows, CC_<target_with_underscores>) of your own is replaced; CFLAGS and
# TARGET_CFLAGS still apply.
# JUST_PREBUILT_STD keeps them.
#
# On armv7, also compile everything (std, our crates and the C dependencies)
# to Thumb-2 instead of A32 instructions, which is much smaller. Every
# ARMv7-A core runs Thumb-2. `-Zllvm-target-feature` is the replacement for
# `-C target-feature=+thumb-mode`, which rustc is phasing out (rust#162235);
# it needs std built with it, so armv7 runs with JUST_FOR_RELEASE but without
# build-std (check, clippy, unit-tests) fail, and so do build scripts' rustc
# probes for the target: e.g. num-traits, rustix and thiserror take their
# fallbacks for newer std APIs (same size). zig cc ignores `-mthumb`, so it
# gets clang's target feature instead; that doesn't define `__thumb__` /
# `__thumb2__`, so C code that checks those (e.g. for inline asm) sees A32.
thumb := if (no-unwind-tables / target) =~ "^true/armv7-" { "true" } else { "" }
rustc-thumb := if thumb != "" { " -Zllvm-target-feature=+thumb-mode" } else { "" }
cflags-thumb := if thumb == "" { ""
    } else if use-cargo-zigbuild != "" { " -Xclang -target-feature -Xclang +thumb-mode"
    } else { " -mthumb" }
# With rust-lld (see lld-build), C is compiled to bitcode (`-flto`, see
# linker-plugin-lto), except for aarch64 on a Mac: Apple's clang marks every C
# function there to probe the stack by calling `___chkstk_darwin` (in large
# frames), which LLVM's arm64 backend can't do, so rust-lld's LTO aborts
# ("Unsupported stack probing method").
cflags-lld := if glibc-sysroot-build != "" { " -flto --sysroot=" + glibc-sysroot
    } else if musl-lld-build != "" { " -flto"
    } else if (macos-lld-build / target-arch / os()) == "true/arm64/macos" { " -fno-lto"
    } else if macos-lld-build != "" { " -flto"
    } else { "" }
# On x86_64, aws-lc has two copies of its assembly for curve25519 (with and
# without BMI2/ADX, picked at run time), each with the same big tables of
# precomputed points, which don't compress. This define, which aws-lc's own
# build sets for old assemblers, leaves both out. curve25519 then uses the
# portable C code, as it always does on Windows. SHA-3 (used by ML-KEM) falls
# back to C too, and RSA to its plain assembly. All of that is slower, but a TLS
# handshake needs only a few of these operations.
# It is an internal switch of aws-lc: check it again when aws-lc is upgraded.
cflags-aws-lc := if target-arch == "x64" { " -DMY_ASSEMBLER_IS_TOO_OLD_FOR_ADX_AVX2" } else { "" }
cflags := if windows-lld-build != "" { "-flto"
    } else { "-fno-asynchronous-unwind-tables -fno-unwind-tables" + cflags-thumb + cflags-lld + cflags-aws-lc }
cc := if glibc-sysroot-build != "" { "clang"
    } else if windows-lld-build != "" { "clang-cl"
    } else if (macos-lld-build / os()) == "true/linux" { "clang"
    } else { "" }
cargo-env := if release-buildstd == "" { "" } else {
    "env RUSTC_BOOTSTRAP=1 " + (if (no-unwind-tables + windows-lld-build) == "" { "" } else {
        "CFLAGS_" + replace(target, "-", "_") + "='" + cflags + "' " + (if cc != "" {
            "CC_" + replace(target, "-", "_") + "=" + cc + " "
        } else { "" })
    })
}

# which tool to use for compiling
cargo-bin := cargo-env + (if use-auditable != "" {
    "cargo-auditable auditable"
} else {
    cargo
})

# In musl release builds in CI that rust-lld doesn't link (see lld-build),
# statically link gcclibs.
rustc-gcclibs := if musl-lld-build != "" { ""
} else if (cargo-profile / ci-or-no / target-libc) == "release/ci/musl" {
    if use-cargo-zigbuild != "" { "-C link-arg=-static-libgcc" } else { " -C link-arg=-lgcc -C link-arg=-static-libgcc" }
} else { "" }

# disable default features in CI for debug builds, for speed
cargo-no-default-features := if default-features == "false" { " --no-default-features"
    } else if default-features == "true" { ""
    } else if (cargo-profile / ci-or-no) == "dev/ci" { " --no-default-features"
    } else if (cargo-profile / ci-or-no) == "release/ci" { " --no-default-features"
    } else { "" }

# macOS and Windows releases resolve names with the OS resolver (`--dns system`),
# which, unlike hickory-dns, uses the OS DNS cache, the OS encrypted DNS and VPN /
# per-domain DNS rules.
trust-dns-feature := if target-os =~ "^(macos|windows)$" { "" } else { "trust-dns," }

support-pkg-config := if target == target-host {
    if target-os == "linux" { "true" } else { "" }
} else { "" }

h3-features := if enable-h3 != "" { ",http3" } else { "" }
cargo-features := trim_end_match(if override-features != "" { override-features + h3-features
    } else if (cargo-profile / ci-or-no) == "dev/ci" { "git,rustls,fancy-with-backtrace,zstd-thin,log_max_level_debug,zlib-rs,github-attestations,openpgp-signing,sigstore-signing,ssh-signing" + (if support-pkg-config != "" { ",pkg-config" } else { "" }) + h3-features + extra-features
    } else if (cargo-profile / ci-or-no) == "release/ci" { "git,static,rustls," + trust-dns-feature + "fancy-no-backtrace,zstd-thin,log_release_max_level_debug,cross-lang-fat-lto,zlib-rs,github-attestations,openpgp-signing,sigstore-signing,ssh-signing" + h3-features + extra-features
    } else if extra-features != "" { extra-features + h3-features
    } else if enable-h3 != "" { "http3"
    } else { ""
}, ",")

# Release builds carry line tables so the `.full` packages can ship debug
# symbols; the binaries in the plain packages stay stripped:
# - linux: debuginfo stays in the binary and `split-debuginfo` (below) moves it
#   into `<bin>.debug`, leaving a `.gnu_debuglink`.
# - macos: rustc runs dsymutil (packed) before stripping, giving `<bin>.dSYM`.
# - windows: `strip = "none"` makes rustc pass `/DEBUG`, giving `<crate>.pdb`;
#   the exe itself never contains debuginfo or symbols with msvc.
cargo-debuginfo := if for-release == "" { ""
    } else if target-os == "linux" { " --config='profile.release.debug=\"line-tables-only\"' --config='profile.release.split-debuginfo=\"off\"' --config='profile.release.strip=\"none\"'"
    } else if target-os == "macos" { " --config='profile.release.debug=\"line-tables-only\"' --config='profile.release.split-debuginfo=\"packed\"'"
    } else if target-os == "windows" { " --config='profile.release.debug=\"line-tables-only\"' --config='profile.release.split-debuginfo=\"packed\"' --config='profile.release.strip=\"none\"'"
    } else { ""
}

# MIR optimisation level (defaults to 2, bring it up to 4 for release builds)
# **DISABLED because it's buggy**
rustc-miropt := "" # if for-release != "" { " -Z mir-opt-level=4" } else { "" }

# LLVM options that make release binaries smaller, tuned with full
# x86_64-unknown-linux-gnu builds:
# - apply-ext-tsp-for-size: size-aware basic block layout
# - disable-machine-licm: don't hoist loop-invariant machine code
# - disable-lsr: no loop strength reduction
# - tail-merge-size=2: merge shorter common tails
# - min-jump-table-entries=6: no jump tables for small switches. AArch64
#   and RISC-V ignore it and read their own option.
# All of them are codegen options, so they go wherever codegen runs. With
# linker-plugin-lto (the rust-lld builds), rustc only emits bitcode and
# rust-lld's LTO does the codegen, so they go to rust-lld through lld-mllvm,
# which sets min-jump-table-entries per architecture, and not to rustc.
# Otherwise they go to rustc. Each rustc process applies
# them to every crate, including those built at opt-level 3 for speed
# (zlib-rs, miniz_oxide); their inflate speed on x86_64 stayed the same.
# In rustc's own LTO, lowering the inliner thresholds made the binary bigger.
# Re-check the options on LLVM upgrades: an unknown option fails the build at
# cargo's first rustc call, and an option can also silently stop doing
# anything.
llvm-codegen-size-opts := "-apply-ext-tsp-for-size -disable-machine-licm -disable-lsr -tail-merge-size=2"
min-jump-table-entries := if target =~ "^aarch64" {
    "-aarch64-min-jump-table-entries"
} else if target =~ "^riscv" {
    "-riscv-min-jump-table-entries"
} else {
    "-min-jump-table-entries"
}
llvm-size-opts := llvm-codegen-size-opts + " " + min-jump-table-entries + "=6"

# Link with rustup's rust-lld (see lld-build): its LLVM is rustc's, so it can
# read rustc's bitcode (linker-plugin-lto below). Musl runs it directly, with
# rustup's crt objects and libc (`link-self-contained=yes`). Gnu needs the
# sysroot's glibc and crt objects, so clang drives the link there (and
# compiles the C dependencies, see linker-plugin-lto). Windows runs it as lld-link, which takes only
# the `-mllvm` knobs below (rustc already passes `/OPT:REF,ICF`). macOS runs
# it as ld64.lld under cc, through .github/scripts/macos-linker.sh (see
# there), with macos-lld-args and the `-mllvm` knobs.
#
# The `-mllvm` knobs apply to rust-lld's LTO: the codegen options of
# llvm-size-opts (above), a lower inline call penalty, which makes
# rust-lld's LTO smaller (unlike rustc's own), and less loop alignment.
# The rest was tuned per architecture on its musl build (macOS and Windows
# x86_64 use the x86_64 set), and again on aarch64 macOS, which differs from
# the other aarch64 builds in the first two:
# - inline-threshold: how much the inliner may grow the code
# - aarch64-code-layout-opt-enable=fcmp-fcsel: on Apple's CPUs, LLVM aligns
#   `cmp` + `csel` pairs in functions not optimised for size (zlib-rs) to 64
#   bytes, so that they fuse. A Mach-O object has one alignment for all of its
#   code, so ld64.lld then also pads other functions (74 KB). Listing only the
#   floating-point pairs, which the default apple-m1 doesn't fuse, turns it
#   off.
# - min-jump-table-entries: see llvm-size-opts
# - jump-threading-threshold=10: duplicate fewer blocks to thread jumps
# - enable-global-merge-func: turn functions that differ only in constants
#   into thunks around copies that take the constants as parameters; lld's
#   ICF then folds the identical copies. Without ICF (32-bit Arm, see
#   lld-icf) the binary gets bigger, so armv7 uses enable-merge-functions,
#   which merges only identical functions, instead.
# - enable-misched=false: no machine instruction scheduling before register
#   allocation, so the code keeps a more regular order that compresses
#   better. Wide out-of-order cores reorder anyway, but in-order cores
#   (Cortex-A53/A55, the SiFive U74 of most RISC-V boards) lose speed in
#   hot loops, the C dependencies' included (zstd and xz decoding are in
#   rust-lld's LTO too): llvm-mca's static estimate for the hot decode
#   loops is clearly slower on both, not measured on hardware.
# - x86-br-merging-base-cost=0: merge fewer conditions into one branch.
# - vectorize-slp=false: no SLP vectorizer, which rustc doesn't run at
#   opt-level z either. In rust-lld's LTO for x86_64 macOS it produced
#   invalid IR with a higher inline threshold (LLVM 23), failing the link.
lld-mllvm := llvm-codegen-size-opts + " -inline-call-penalty=10 -align-loops=1" + (if target =~ "^aarch64" {
    (if target-os == "macos" { " -inline-threshold=15 -aarch64-code-layout-opt-enable=fcmp-fcsel " } else { " -inline-threshold=10 " })
        + min-jump-table-entries + "=6 -jump-threading-threshold=10 -enable-global-merge-func -enable-misched=false"
} else if target =~ "^x86_64" {
    " -inline-threshold=15 " + min-jump-table-entries + "=13 -jump-threading-threshold=10 -enable-global-merge-func -x86-br-merging-base-cost=0 -vectorize-slp=false"
} else if target =~ "^riscv" {
    " -inline-threshold=15 " + min-jump-table-entries + "=10 -enable-global-merge-func -enable-misched=false"
} else {
    " -inline-threshold=10 " + min-jump-table-entries + "=6 -enable-merge-functions"
})
# rustc tells rust-lld's LTO the CPU but not the target's features; on
# riscv64gc that prints a "Hard-float 'd' ABI" warning, and functions LTO
# creates without features could get the soft-float ABI.
# (Gnu passes lld-args through clang's `-Wl,`, which splits them at commas,
# and has no riscv64 sysroot, so this is musl only.)
lld-mattr := if (musl-lld-build / target) =~ "^true/riscv64gc-" { " -plugin-opt=-mattr=+m,+a,+f,+d,+c,+zicsr,+zifencei" } else { "" }
# No ICF on 32-bit Arm (or x86): their relocations are REL (the addend sits
# in the instruction or data word), which LLD 23's ICF ignores when the
# target is in a mergeable section (llvm/llvm-project#32772, #138764). It
# then folds code and data that refer to different constants, e.g. two
# `type_id`s, which made clap abort in an armv7 musl build with many LTO
# objects. Fixed in LLD 24 (llvm/llvm-project#249038): re-enable ICF there
# once rustup's rust-lld has it.
lld-icf := if target =~ "^(arm|thumb|i[3-6]86)" { "" } else { "--icf=safe " }
# Put similar functions and constants next to each other. The binary keeps its
# size, but the packages compress better: gzip and zip only find repetitions
# within 32 KiB. The first start after a reboot reads a bit more of the file.
# Needs LLD 23.
lld-sort := "--bp-compression-sort-section=.text* --bp-compression-sort-section=.rodata*"
lld-args := lld-icf + "-O2 " + lld-sort + replace_regex(" " + lld-mllvm, " -", " -mllvm=-") + lld-mattr
# What ld64.lld gets besides the knobs:
# - --bp-compression-sort-section: the same as lld-sort. Not for __DATA_CONST,
#   which gets bigger.
# - -no_function_starts: leave out the table of function addresses. Only
#   debuggers and profilers use it, to tell functions apart and to unwind,
#   and with the `.full` package's debug info they don't need it.
macos-lld-args := "--icf=safe --bp-compression-sort-section=__TEXT__* -no_function_starts"
rust-lld := if glibc-sysroot-build != "" {
    " -C linker=clang -C link-arg=--target=" + target + " -C link-arg=--sysroot=" + glibc-sysroot + " -Z unstable-options -C link-self-contained=+linker -C linker-features=+lld"
        + (if glibc-relr != "" { " -C link-arg=-Wl,-z,pack-relative-relocs" } else { "" })
        + replace_regex(" " + lld-args, " ", " -C link-arg=-Wl,")
} else if musl-lld-build != "" {
    " -C linker=rust-lld -C linker-flavor=ld.lld -C link-self-contained=yes" + replace_regex(" " + lld-args, " ", " -C link-arg=")
} else if macos-lld-build != "" {
    " -C linker=" + justfile_directory() / ".github/scripts/macos-linker.sh" + replace_regex(" " + macos-lld-args, " -", " -C link-arg=-Wl,-") + replace_regex(" " + lld-mllvm, " -", " -C link-arg=-Wl,-mllvm,-")
} else if windows-lld-build != "" {
    " -C linker=rust-lld -C linker-flavor=lld-link" + replace_regex(" " + lld-mllvm, " -", " -C link-arg=-mllvm:-")
} else { "" }

# rustc emits its fat-LTO module as bitcode, and rust-lld optimises it once
# more before codegen, together with the C dependencies' bitcode (cflags has
# `-flto`, which merges them into that module; cc-rs alone would pick
# `-flto=thin`). That needs the C compiler's LLVM major version to be no
# newer than rustc's, or rust-lld can't read the C bitcode and the link
# fails; then pin the C compiler (zig comes from zigbuild-requirements.txt)
# or set `-fno-lto` for that target in cflags-lld.
linker-plugin-lto := if lld-build != "" { " -C linker-plugin-lto" } else { "" }

# llvm-size-opts for rustc's codegen; with linker-plugin-lto rust-lld does
# the codegen and gets them through lld-mllvm instead.
rustc-llvm-args := if for-release == "" { ""
    } else if linker-plugin-lto != "" { ""
    } else { replace_regex(" " + llvm-size-opts, " -", " -C llvm-args=-") }

target-glibc-ver-postfix := if glibc-version != "" {
    if use-cargo-zigbuild != "" {
        "." + glibc-version
    } else {
        ""
    }
} else {
    ""
}

toolchain-name := if nightly-buildstd != "" { "nightly" } else { "stable" }
cargo-nightly-args := if toolchain-name == "nightly" {
    " -Zprofile-hint-mostly-unused"
} else {
    ""
}

cargo-check-args := (" --target ") + (target) + (target-glibc-ver-postfix) + (cargo-buildstd) + (if extra-build-args != "" { " " + extra-build-args } else { "" })
cargo-build-args := (if for-release != "" { " --release" } else { "" }) + cargo-nightly-args + (cargo-check-args) + (cargo-no-default-features) + (if cargo-features != "" { " --features " + cargo-features } else { "" }) + (if timings != "" { " --timings" } else { "" }) + cargo-debuginfo
export RUSTFLAGS := (linker-plugin-lto) + (rustc-gcclibs) + (rustc-miropt) + (rust-lld) + (rustc-unwind-tables) + (rustc-thumb) + (rustc-musl-static) + (rustc-llvm-args) + (if enable-h3 != "" { " --cfg reqwest_unstable" } else { "" })


# libblocksruntime-dev provides compiler-rt
ci-apt-deps := if target == "x86_64-unknown-linux-gnu" { "liblzma-dev libzip-dev libzstd-dev"
    } else { "" }

[linux]
ci-install-deps:
    if [ -n "{{ci-apt-deps}}" ]; then sudo apt update && sudo apt install -y --no-install-recommends {{ci-apt-deps}}; fi
    if [ -n "{{use-cargo-zigbuild}}" ]; then pip3 install -r zigbuild-requirements.txt; fi

[macos]
[windows]
ci-install-deps:

# x86_64h-apple-darwin does not contain pre-built libstd, instead we will
# install rust-src and use build-std to build it.
target-name := if target == "x86_64h-apple-darwin" { "" } else { target }
default-components := if cargo-buildstd != "" { "rust-src" } else { "" }

toolchain components=default-components:
    rustup toolchain install {{toolchain-name}} {{ if components != "" { "--component " + components } else { "" } }} --no-self-update --profile minimal {{ if target-name != "" { "--target " + target-name } else { "" } }}
    rustup override set {{toolchain-name}}

print-env:
    @echo "env RUSTFLAGS='$RUSTFLAGS', CARGO='$CARGO'"

print-rustflags:
    @echo "$RUSTFLAGS"

build: print-env
    {{ if glibc-relr != "" { if glibc-sysroot-build == "" { error("JUST_GLIBC_RELR needs a Linux gnu release build with JUST_GLIBC_SYSROOT") } else { "" } } else { "" } }}
    {{cargo-bin}} build {{cargo-build-args}}

check: print-env
    {{cargo-bin}} check {{cargo-build-args}} --profile check-only
    {{cargo-bin}} check -p binstalk-downloader --no-default-features --profile check-only
    {{cargo-bin}} check -p cargo-binstall --no-default-features --features rustls {{cargo-check-args}} --profile check-only
    {{cargo-env}}cargo-hack hack check -p binstalk-downloader \
        --feature-powerset \
        --include-features default \
        --profile check-only \
        {{cargo-check-args}}

get-output file outdir=".":
    test -d "{{outdir}}" || mkdir -p {{outdir}}
    # -L: a .dSYM is a symlink.
    cp -RL {{ output-folder / file }} {{outdir}}/{{ file_name(file) }}
    -ls -l {{outdir}}/{{ file_name(file) }}

get-binary outdir=".": (get-output output-filename outdir)
    -chmod +x {{ outdir / output-filename }}

# The binary under test detects its host with `$CARGO -vV` first, which
# answers for the machine running the tests. Linux targets of another
# architecture run emulated: use cargo-zigbuild there, whose `-vV` fails, so
# that detection falls back to what the emulated binary sees, and which can
# cross-compile for the tests that install from source.
e2e-cargo := if target-os != "linux" { cargo
    } else if replace_regex(target, "-.*", "") == replace_regex(target-host, "-.*", "") { cargo
    } else { "cargo-zigbuild" }

e2e-test file *arguments:
    CARGO={{e2e-cargo}} bash e2e-tests/run_tests.sh {{file}} {{output-path}} {{arguments}}

e2e-test-live: (e2e-test "live")
e2e-test-subcrate: (e2e-test "subcrate")
e2e-test-manifest-path: (e2e-test "manifest-path")
e2e-test-other-repos: (e2e-test "other-repos")
e2e-test-strategies: (e2e-test "strategies")
e2e-test-version-syntax: (e2e-test "version-syntax")
e2e-test-upgrade: (e2e-test "upgrade")
e2e-test-self-upgrade-no-symlink: (e2e-test "self-upgrade-no-symlink")
e2e-test-uninstall: (e2e-test "uninstall")
e2e-test-crates2-json: (e2e-test "crates2-json")
e2e-test-no-track: (e2e-test "no-track")
e2e-test-git: (e2e-test "git")
e2e-test-registries: (e2e-test "registries")
e2e-test-continue-on-failure: (e2e-test "continue-on-failure")
e2e-test-failed-install: (e2e-test "failed-install")
e2e-test-failed-crate: (e2e-test "failed-crate")
e2e-test-private-github-repo: (e2e-test "private-github-repo")
e2e-test-self-install: (e2e-test "self-install")
e2e-test-specific-binaries: (e2e-test "specific-binaries")
e2e-test-features: (e2e-test "features")
e2e-test-skipping-required-bin: (e2e-test "skipping-required-bin")
e2e-test-telemetry-confirm: (e2e-test "telemetry-confirm")
e2e-test-list-and-prune: (e2e-test "list-and-prune")
e2e-test-auto-prune: (e2e-test "auto-prune")
e2e-test-aliases: (e2e-test "aliases")
e2e-test-shadowed-bin: (e2e-test "shadowed-bin")
e2e-test-http-faults: (e2e-test "http-faults")
e2e-test-target-arch: (e2e-test "target-arch")
e2e-test-registry-auth: (e2e-test "registry-auth")
e2e-test-pkg-url-hint: (e2e-test "pkg-url-hint")
e2e-test-manifest-lock: (e2e-test "manifest-lock")
e2e-test-dry-run: (e2e-test "dry-run")
e2e-test-shared-package: (e2e-test "shared-package")
e2e-test-multicall-bins: (e2e-test "multicall-bins")
e2e-test-old-bins: (e2e-test "old-bins")
e2e-test-candidate-repos: (e2e-test "candidate-repos")
e2e-test-mirror: (e2e-test "mirror")

# WinTLS (Windows in CI) does not have TLS 1.3 support
[windows]
e2e-test-tls: (e2e-test "tls" "1.2")
[linux]
[macos]
e2e-test-tls: (e2e-test "tls" "1.2") (e2e-test "tls" "1.3")

e2e-test-signing: (e2e-test "signing")
e2e-test-github-attestations: (e2e-test "github-attestations")
e2e-test-unpack-limit: (e2e-test "unpack-limit")

# taplo ships a zip rather than a single compressed binary on Windows.
[linux]
[macos]
e2e-test-compressed-bin: (e2e-test "compressed-bin")
[windows]
e2e-test-compressed-bin:

# Windows has no fifos.
[linux]
[macos]
e2e-test-ctrl-c: (e2e-test "ctrl-c")
[windows]
e2e-test-ctrl-c:

e2e-test-per-bin-pkg-url: (e2e-test "per-bin-pkg-url")
e2e-test-per-bin-sccache: (e2e-test "per-bin-sccache")

# Linux-only: checks glibc/musl compatibility of downloaded ELF binaries.
[linux]
e2e-test-host-compat: (e2e-test "host-compat")
[macos]
[windows]
e2e-test-host-compat:

[parallel]
e2e-tests: e2e-test-live e2e-test-manifest-path e2e-test-git e2e-test-other-repos e2e-test-strategies e2e-test-version-syntax e2e-test-upgrade e2e-test-tls e2e-test-self-upgrade-no-symlink e2e-test-uninstall e2e-test-crates2-json e2e-test-subcrate e2e-test-no-track e2e-test-registries e2e-test-signing e2e-test-github-attestations e2e-test-unpack-limit e2e-test-continue-on-failure e2e-test-failed-install e2e-test-failed-crate e2e-test-private-github-repo e2e-test-specific-binaries e2e-test-skipping-required-bin e2e-test-telemetry-confirm e2e-test-self-install e2e-test-features e2e-test-list-and-prune e2e-test-auto-prune e2e-test-aliases e2e-test-shadowed-bin e2e-test-http-faults e2e-test-target-arch e2e-test-compressed-bin e2e-test-pkg-url-hint e2e-test-manifest-lock e2e-test-ctrl-c e2e-test-dry-run e2e-test-shared-package e2e-test-multicall-bins e2e-test-old-bins e2e-test-candidate-repos e2e-test-per-bin-pkg-url e2e-test-per-bin-sccache e2e-test-host-compat e2e-test-mirror e2e-test-registry-auth

unit-tests: print-env
    cargo test --no-run --target {{target}}
    cargo nextest run --target {{target}} --no-tests=pass {{cargo-nextest-additional-args}}
    cargo test --doc --target {{target}}

test: unit-tests build e2e-tests

clippy: print-env
    {{cargo-bin}} clippy --no-deps -- -D clippy::all

doc: print-env
    {{cargo-bin}} doc --no-deps --workspace

fmt: print-env
    cargo fmt --all -- --check

fmt-check: fmt

# Regenerate HELP.md from the clap args.
update-help-md: print-env
    cargo run -p cargo-binstall --features clap-markdown unused-crate-name --markdown-help > HELP.md

# Regenerate the `<!-- BEGIN generated:... -->` sections of SUPPORT.md from the
# crates' source, through binstalk-fetchers' `support_md` test.
update-support-md: print-env
    BINSTALL_UPDATE_DOCS=1 cargo test -p binstalk-fetchers --lib support_md

# Regenerate the README download table from release-packages.yml.
update-readme-download-table:
    ./.github/scripts/gen-readme-download-table.sh

# Regenerate every document derived from the source.
update-docs: update-help-md update-support-md update-readme-download-table

# Fail if a document derived from the source is out of date.
check-docs: update-docs
    git diff --exit-code

lint: clippy fmt-check doc

# Rm dev-dependencies for `cargo-check` and clippy to speedup compilation.
# This is a workaround for the cargo nightly option `-Z avoid-dev-deps`
avoid-dev-deps:
    for crate in ./crates/*; do \
        sed 's/\[dev-dependencies\]/[workaround-avoid-dev-deps]/g' "$crate/Cargo.toml" >"$crate/Cargo.toml.tmp"; \
        mv "$crate/Cargo.toml.tmp" "$crate/Cargo.toml" \
    ; done

package-dir:
    rm -rf packages/prep
    mkdir -p packages/prep
    cp crates/bin/LICENSE packages/prep
    cp README.md packages/prep
    -cp minisign.pub packages/prep

# Move the debuginfo of an ELF binary into `<bin>.debug` next to it, then
# strip the binary and point it at that file with a `.gnu_debuglink`, which
# gdb and lldb look up in the binary's directory. llvm-objcopy from rustup
# handles every target we cross-compile to, unlike the host's binutils.
split-debuginfo bin:
    #!/usr/bin/env bash
    set -euxo pipefail
    rustup component add llvm-tools
    objcopy="$(rustc --print sysroot)/lib/rustlib/{{target-host}}/bin/llvm-objcopy"
    cd "$(dirname '{{bin}}')"
    name="$(basename '{{bin}}')"
    "$objcopy" --only-keep-debug "$name" "$name.debug"
    "$objcopy" --strip-all --add-gnu-debuglink="$name.debug" "$name"
    ls -l "$name" "$name.debug"

# The package recipes expect JUST_FOR_RELEASE, which is what produces the
# debug files (see cargo-debuginfo).
package-prepare: build package-dir
    just package-prepare-{{target-os}}

package-prepare-macos:
    just get-binary packages/prep
    just get-output cargo-binstall.dSYM packages/prep
    # The dSYM must hold the Rust code's line tables, not only the C
    # dependencies' (dsymutil succeeds either way, e.g. if it can't find
    # ld64.lld's LTO objects; see .github/scripts/macos-linker.sh).
    {{dwarfdump}} --debug-line packages/prep/cargo-binstall.dSYM | grep '\.rs"' >/dev/null

    just get-output detect-wasi{{output-ext}} packages/prep
    just get-output detect-wasi.dSYM packages/prep

    just get-output detect-targets{{output-ext}} packages/prep
    just get-output detect-targets.dSYM packages/prep

package-prepare-linux:
    just get-binary packages/prep
    just split-debuginfo packages/prep/cargo-binstall

    just get-output detect-wasi packages/prep
    just split-debuginfo packages/prep/detect-wasi

    just get-output detect-targets packages/prep
    just split-debuginfo packages/prep/detect-targets

# underscored pdb name needs to remain for debuggers to find the file properly
# (cargo uplifts it under that name; since the build-dir layout v2 of cargo
# 1.100 the deps folder is no longer next to the output folder)
package-prepare-windows:
    just get-binary packages/prep
    just get-output cargo_binstall.pdb packages/prep

    just get-output detect-wasi.exe packages/prep
    just get-output detect_wasi.pdb packages/prep

    just get-output detect-targets.exe packages/prep
    just get-output detect_targets.pdb packages/prep

[macos]
lipo-prepare: package-dir
    just target=aarch64-apple-darwin build get-binary packages/prep/arm64
    just target=x86_64-apple-darwin build get-binary packages/prep/x64

    just target=aarch64-apple-darwin get-binary packages/prep/arm64
    just target=x86_64-apple-darwin get-binary packages/prep/x64
    lipo -create -output packages/prep/{{output-filename}} packages/prep/{arm64,x64}/{{output-filename}}

    just target=aarch64-apple-darwin get-output detect-wasi{{output-ext}} packages/prep/arm64
    just target=x86_64-apple-darwin get-output detect-wasi{{output-ext}} packages/prep/x64
    lipo -create -output packages/prep/detect-wasi{{output-ext}} packages/prep/{arm64,x64}/detect-wasi{{output-ext}}

    just target=aarch64-apple-darwin get-output detect-targets{{output-ext}} packages/prep/arm64
    just target=x86_64-apple-darwin get-output detect-targets{{output-ext}} packages/prep/x64
    lipo -create -output packages/prep/detect-targets{{output-ext}} packages/prep/{arm64,x64}/detect-targets{{output-ext}}

    rm -rf packages/prep/{arm64,x64}


# The plain packages, which installs and self-upgrades download, are
# compressed harder than `gzip -9`/`zip -9`, for smaller downloads: zopfli
# (`pigz -11`) for the .tgz and 7-Zip's deflate (`7z a -mx9`, as on Windows)
# for the macOS zips. Both are still plain gzip/zip that every tool reads.
# The .full packages, which carry the large debug files, keep -9. Locally,
# this needs pigz for Linux and p7zip's `7z` for macOS (`brew install p7zip`).
package: package-prepare
    just package-{{target-os}}

package-linux:
    cd packages/prep && tar cv {{output-filename}} | pigz -11 > "../cargo-binstall-{{target}}{{package-suffix}}.tgz"
    tar tvzf "packages/cargo-binstall-{{target}}{{package-suffix}}.tgz" | grep -q '^-rwx'
    cd packages/prep && tar cv * | gzip -9 > "../cargo-binstall-{{target}}{{package-suffix}}.full.tgz"

package-macos:
    cd packages/prep && 7z a -mx9 "../cargo-binstall-{{target}}.zip" {{output-filename}}
    unzip -Z "packages/cargo-binstall-{{target}}.zip" | grep -q '^-rwx'
    cd packages/prep && zip -r -9 "../cargo-binstall-{{target}}.full.zip" *

package-windows:
    cd packages/prep && 7z a -mx9 "../cargo-binstall-{{target}}.zip" {{output-filename}}
    cd packages/prep && 7z a -mx9 "../cargo-binstall-{{target}}.full.zip" *

[macos]
package-lipo: lipo-prepare
    cd packages/prep && 7z a -mx9 "../cargo-binstall-universal-apple-darwin.zip" {{output-filename}}
    unzip -Z "packages/cargo-binstall-universal-apple-darwin.zip" | grep -q '^-rwx'
    cd packages/prep && zip -r -9 "../cargo-binstall-universal-apple-darwin.full.zip" *

# Apple's tools, or LLVM's on other systems.
lipo := if os() == "macos" { "lipo" } else { "llvm-lipo" }
dwarfdump := if os() == "macos" { "dwarfdump" } else { "llvm-dwarfdump" }

# assuming x64 and arm64 packages are already built, extract and lipo them
repackage-lipo: package-dir
    mkdir -p packages/prep/arm64 packages/prep/x64
    cd packages/prep/x64 && unzip -o "../../cargo-binstall-x86_64-apple-darwin.full.zip"
    cd packages/prep/arm64 && unzip -o "../../cargo-binstall-aarch64-apple-darwin.full.zip"

    just lipo-bin cargo-binstall
    just lipo-bin detect-wasi
    just lipo-bin detect-targets

    just lipo-dsym cargo-binstall
    just lipo-dsym detect-wasi
    just lipo-dsym detect-targets

    rm -rf packages/prep/arm64 packages/prep/x64
    cd packages/prep && 7z a -mx9 "../cargo-binstall-universal-apple-darwin.zip" {{output-filename}}
    unzip -Z "packages/cargo-binstall-universal-apple-darwin.zip" | grep -q '^-rwx'
    cd packages/prep && zip -r -9 "../cargo-binstall-universal-apple-darwin.full.zip" *

lipo-bin bin:
    {{lipo}} -create -output packages/prep/{{bin}} packages/prep/arm64/{{bin}} packages/prep/x64/{{bin}}

# Merge the per-arch dSYM bundles of an extracted .full package into a
# universal one; lldb picks the slice by the binary's UUID. The DWARF file in
# a bundle is named after the crate (cargo_binstall), not the binary.
lipo-dsym bin:
    rm -rf packages/prep/{{bin}}.dSYM
    cp -R packages/prep/arm64/{{bin}}.dSYM packages/prep/{{bin}}.dSYM
    -cp -R packages/prep/x64/{{bin}}.dSYM/Contents/Resources/Relocations/. packages/prep/{{bin}}.dSYM/Contents/Resources/Relocations/
    cd packages/prep && for dwarf in {{bin}}.dSYM/Contents/Resources/DWARF/*; do {{lipo}} -create -output "$dwarf" "arm64/$dwarf" "x64/$dwarf"; done
    {{dwarfdump}} --uuid packages/prep/{{bin}} packages/prep/{{bin}}.dSYM
