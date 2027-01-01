# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.15.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.14.0...binstalk-types-v0.15.0) - 2027-01-01

### Added

- add --versioned, deprecate --no-symlinks for --no-versioned ([#3111](https://github.com/cargo-bins/cargo-binstall/pull/3111))
- [**breaking**] `Remote` and `Download` traits, implemented by `Client` ([#3075](https://github.com/cargo-bins/cargo-binstall/pull/3075))
- [**breaking**] install only to what a `WriteDir` writes to ([#3063](https://github.com/cargo-bins/cargo-binstall/pull/3063))
- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))
- pick packages by the host glibc with cfg(binstall_host_glibc_has) ([#3003](https://github.com/cargo-bins/cargo-binstall/pull/3003))

### Fixed

- build the crate at `--manifest-path`, not the one in the registry ([#3141](https://github.com/cargo-bins/cargo-binstall/pull/3141))
- redact a password with a raw `/`, `?` or `#` in urls ([#3138](https://github.com/cargo-bins/cargo-binstall/pull/3138))
- guess pkg-fmt from the path of pkg-url, not its query ([#3126](https://github.com/cargo-bins/cargo-binstall/pull/3126))
- [**breaking**] warn if a failing server can't tell whether a package exists ([#3115](https://github.com/cargo-bins/cargo-binstall/pull/3115))
- *(binstalk-registry)* [**breaking**] stop waiting for cargo's lock on Ctrl-C ([#3058](https://github.com/cargo-bins/cargo-binstall/pull/3058))
- redact urls in the logs and errors of pkg-url, repository and registry ([#3045](https://github.com/cargo-bins/cargo-binstall/pull/3045))
- *(binstalk-types)* handle `{{` and `}}` in `message!` literals ([#3019](https://github.com/cargo-bins/cargo-binstall/pull/3019))

### Other

- [**breaking**] pick the exit code of a failed registry in the binary, 69 for HTTP ([#3145](https://github.com/cargo-bins/cargo-binstall/pull/3145))
- [**breaking**] make `FoundCrate` a struct instead of a trait ([#3143](https://github.com/cargo-bins/cargo-binstall/pull/3143))
- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- [**breaking**] make the registry a trait ([#3139](https://github.com/cargo-bins/cargo-binstall/pull/3139))
- [**breaking**] put what only `cargo install` needs in `CargoInstall` ([#3136](https://github.com/cargo-bins/cargo-binstall/pull/3136))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- *(fetchers)* decide what verifies a package in one place ([#3097](https://github.com/cargo-bins/cargo-binstall/pull/3097))
- *(bin)* wait for what is uncancellable on exit ([#3110](https://github.com/cargo-bins/cargo-binstall/pull/3110))
- *(types)* [**breaking**] drop `TempPath::persist` and `persist_noclobber` ([#3105](https://github.com/cargo-bins/cargo-binstall/pull/3105))
- *(fetchers)* [**breaking**] don't depend on binstalk-bins ([#3101](https://github.com/cargo-bins/cargo-binstall/pull/3101))
- *(bins)* [**breaking**] find, check and install all bins at once with `BinFiles` ([#3100](https://github.com/cargo-bins/cargo-binstall/pull/3100))
- [**breaking**] move the `Fetcher` trait to binstalk-types ([#3096](https://github.com/cargo-bins/cargo-binstall/pull/3096))
- *(fetchers)* [**breaking**] a `Bins` trait for the bins found in a package ([#3095](https://github.com/cargo-bins/cargo-binstall/pull/3095))
- don't reopen extracted files to only read them ([#3091](https://github.com/cargo-bins/cargo-binstall/pull/3091))
- [**breaking**] git through `Remote::git` ([#3076](https://github.com/cargo-bins/cargo-binstall/pull/3076))
- [**breaking**] write cargo's clones of git indexes with a `WriteDir` ([#3068](https://github.com/cargo-bins/cargo-binstall/pull/3068))
- [**breaking**] write the settings file with a `WriteDir` ([#3065](https://github.com/cargo-bins/cargo-binstall/pull/3065))
- [**breaking**] record installed crates with a `WriteDir` ([#3064](https://github.com/cargo-bins/cargo-binstall/pull/3064))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))
- Report a failed git request like any other ([#3029](https://github.com/cargo-bins/cargo-binstall/pull/3029))
- *(types)* hold an io::Error in an Arc instead of a Mutex ([#3028](https://github.com/cargo-bins/cargo-binstall/pull/3028))

## [0.14.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.13.0...binstalk-types-v0.14.0) - 2026-12-20

### Added

- *(signing)* let a signature require GitHub attestations too ([#2929](https://github.com/cargo-bins/cargo-binstall/pull/2929))
- verify OpenPGP (GnuPG) signatures of packages ([#2827](https://github.com/cargo-bins/cargo-binstall/pull/2827))

### Other

- return futures directly from async fns that wrap one await ([#2964](https://github.com/cargo-bins/cargo-binstall/pull/2964))
- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- Extract each file to a NamedTempFile, held open until installed ([#2934](https://github.com/cargo-bins/cargo-binstall/pull/2934))

## [0.13.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.12.0...binstalk-types-v0.13.0) - 2026-12-12

### Added

- verify GitHub artifact attestations of release assets ([#2826](https://github.com/cargo-bins/cargo-binstall/pull/2826))
- verify SSH signatures (sshsig) of packages ([#2822](https://github.com/cargo-bins/cargo-binstall/pull/2822))
- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))
- `--mirror FROM=TO` to send requests for a url prefix to a mirror ([#2894](https://github.com/cargo-bins/cargo-binstall/pull/2894))
- Add `cfg(binstall_version_at_least = "MAJOR.MINOR")` for overrides ([#2889](https://github.com/cargo-bins/cargo-binstall/pull/2889))

### Fixed

- keep mirror credentials out of errors ([#2906](https://github.com/cargo-bins/cargo-binstall/pull/2906))

### Other

- Store extracted files flat, keep the tree in ExtractedFiles ([#2921](https://github.com/cargo-bins/cargo-binstall/pull/2921))
- TempDir nits from #2912 ([#2919](https://github.com/cargo-bins/cargo-binstall/pull/2919))
- Remove a TempDir only after the ones created inside it ([#2912](https://github.com/cargo-bins/cargo-binstall/pull/2912))

## [0.12.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.11.0...binstalk-types-v0.12.0) - 2026-11-28

### Fixed

- keep credentials out of the install records ([#2884](https://github.com/cargo-bins/cargo-binstall/pull/2884))
- keep tokens out of logs, error messages and --help ([#2872](https://github.com/cargo-bins/cargo-binstall/pull/2872))

### Other

- Detect arm64ec-pc-windows-msvc on Windows ARM64 ([#2842](https://github.com/cargo-bins/cargo-binstall/pull/2842))
- Share repository lookups and downloads between crates installed together ([#2839](https://github.com/cargo-bins/cargo-binstall/pull/2839))
- Hint the exact pkg-url, for a crate's own pkg-url too ([#2814](https://github.com/cargo-bins/cargo-binstall/pull/2814))

## [0.11.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.8...binstalk-types-v0.11.0) - 2026-11-21

### Added

- try the pkg-url of the last install first when updating ([#2800](https://github.com/cargo-bins/cargo-binstall/pull/2800))
- Support single binaries compressed without a tar (gz/bz2/xz/zst) ([#2785](https://github.com/cargo-bins/cargo-binstall/pull/2785))
- Let `bin-dir` name the dir holding the binaries ([#2783](https://github.com/cargo-bins/cargo-binstall/pull/2783))
- symlink aliases for installed binaries ([#2767](https://github.com/cargo-bins/cargo-binstall/pull/2767))

### Other

- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))

## [0.10.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.7...binstalk-types-v0.10.8) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.10.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.6...binstalk-types-v0.10.7) - 2026-04-10

### Added

- support `cargo:token-from-stdout` in private registries ([#2528](https://github.com/cargo-bins/cargo-binstall/pull/2528))
- support `cargo:token` auth for private registries ([#2526](https://github.com/cargo-bins/cargo-binstall/pull/2526))

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.10.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.5...binstalk-types-v0.10.6) - 2026-02-28

### Other

- *(deps)* bump the deps group with 2 updates ([#2491](https://github.com/cargo-bins/cargo-binstall/pull/2491))

## [0.10.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.4...binstalk-types-v0.10.5) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.10.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.3...binstalk-types-v0.10.4) - 2026-01-23

### Added

- Support `cfg` expressions for overrides. ([#2435](https://github.com/cargo-bins/cargo-binstall/pull/2435))

## [0.10.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.2...binstalk-types-v0.10.3) - 2026-01-18

### Other

- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))

## [0.10.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.1...binstalk-types-v0.10.2) - 2025-11-15

### Other

- support tbz ([#2365](https://github.com/cargo-bins/cargo-binstall/pull/2365))

## [0.10.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.10.0...binstalk-types-v0.10.1) - 2025-10-24

### Other

- *(lints)* introduce typos-cli config in `Cargo.toml` and handle typos ([#2337](https://github.com/cargo-bins/cargo-binstall/pull/2337))

## [0.10.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.9.4...binstalk-types-v0.10.0) - 2025-06-06

### Fixed

- fix updating of installed crates manifest on custom sparse registry ([#2178](https://github.com/cargo-bins/cargo-binstall/pull/2178))

## [0.9.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.9.3...binstalk-types-v0.9.4) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.9.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.9.2...binstalk-types-v0.9.3) - 2025-02-11

### Other

- *(deps)* bump the deps group with 2 updates (#2044)

## [0.9.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.9.1...binstalk-types-v0.9.2) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.9.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.9.0...binstalk-types-v0.9.1) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.9.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-types-v0.8.0...binstalk-types-v0.9.0) - 2024-08-10

### Added
- Merge disable strategies ([#1868](https://github.com/cargo-bins/cargo-binstall/pull/1868))
