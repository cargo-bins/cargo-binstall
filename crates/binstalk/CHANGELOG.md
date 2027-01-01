# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.35.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.34.0...binstalk-v0.35.0) - 2027-01-01

### Added

- [**breaking**] `Remote` and `Download` traits, implemented by `Client` ([#3075](https://github.com/cargo-bins/cargo-binstall/pull/3075))
- [**breaking**] install only to what a `WriteDir` writes to ([#3063](https://github.com/cargo-bins/cargo-binstall/pull/3063))
- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))
- pick packages by the host glibc with cfg(binstall_host_glibc_has) ([#3003](https://github.com/cargo-bins/cargo-binstall/pull/3003))
- *(bin)* send git's requests with the same HTTP client ([#3018](https://github.com/cargo-bins/cargo-binstall/pull/3018))

### Fixed

- build the crate at `--manifest-path`, not the one in the registry ([#3141](https://github.com/cargo-bins/cargo-binstall/pull/3141))
- warn if crates installed together have the same bin ([#3108](https://github.com/cargo-bins/cargo-binstall/pull/3108))
- remove the bins an update no longer has, keep record of the others ([#3103](https://github.com/cargo-bins/cargo-binstall/pull/3103))
- record the bins installed with `--bin` on Windows ([#3094](https://github.com/cargo-bins/cargo-binstall/pull/3094))
- remove all new files of a crate that can't be installed ([#3072](https://github.com/cargo-bins/cargo-binstall/pull/3072))
- *(binstalk-registry)* [**breaking**] stop waiting for cargo's lock on Ctrl-C ([#3058](https://github.com/cargo-bins/cargo-binstall/pull/3058))
- *(binstalk)* [**breaking**] make `cargo install` respect `build.jobs` ([#3048](https://github.com/cargo-bins/cargo-binstall/pull/3048))
- *(binstalk)* do not pass BINSTALL_MIRRORS to cargo install ([#3047](https://github.com/cargo-bins/cargo-binstall/pull/3047))
- redact urls in the logs and errors of pkg-url, repository and registry ([#3045](https://github.com/cargo-bins/cargo-binstall/pull/3045))
- *(binstalk)* remove a crate's new binaries when a later one fails ([#3057](https://github.com/cargo-bins/cargo-binstall/pull/3057))
- [**breaking**] write nothing to the install root in a dry run ([#3014](https://github.com/cargo-bins/cargo-binstall/pull/3014))

### Other

- [**breaking**] pick the exit code of a failed registry in the binary, 69 for HTTP ([#3145](https://github.com/cargo-bins/cargo-binstall/pull/3145))
- [**breaking**] make `FoundCrate` a struct instead of a trait ([#3143](https://github.com/cargo-bins/cargo-binstall/pull/3143))
- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- [**breaking**] make the registry a trait ([#3139](https://github.com/cargo-bins/cargo-binstall/pull/3139))
- *(registry)* [**breaking**] one `Registry` type ([#3137](https://github.com/cargo-bins/cargo-binstall/pull/3137))
- [**breaking**] put what only `cargo install` needs in `CargoInstall` ([#3136](https://github.com/cargo-bins/cargo-binstall/pull/3136))
- [**breaking**] put the clients and the signature policy in `FetchContext` ([#3134](https://github.com/cargo-bins/cargo-binstall/pull/3134))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- pin the requests of a whole install from GitHub ([#3122](https://github.com/cargo-bins/cargo-binstall/pull/3122))
- no credentials in the logs or errors of a whole install ([#3120](https://github.com/cargo-bins/cargo-binstall/pull/3120))
- *(bin)* wait for what is uncancellable on exit ([#3110](https://github.com/cargo-bins/cargo-binstall/pull/3110))
- *(types)* [**breaking**] drop `TempPath::persist` and `persist_noclobber` ([#3105](https://github.com/cargo-bins/cargo-binstall/pull/3105))
- *(fetchers)* [**breaking**] don't depend on binstalk-bins ([#3101](https://github.com/cargo-bins/cargo-binstall/pull/3101))
- [**breaking**] move the `Fetcher` trait to binstalk-types ([#3096](https://github.com/cargo-bins/cargo-binstall/pull/3096))
- *(fetchers)* [**breaking**] a `Bins` trait for the bins found in a package ([#3095](https://github.com/cargo-bins/cargo-binstall/pull/3095))
- *(fetchers)* [**breaking**] share one fetcher per strategy between all crates ([#3092](https://github.com/cargo-bins/cargo-binstall/pull/3092))
- *(binstalk)* [**breaking**] don't depend on `binstalk-downloader` ([#3090](https://github.com/cargo-bins/cargo-binstall/pull/3090))
- don't reopen extracted files to only read them ([#3091](https://github.com/cargo-bins/cargo-binstall/pull/3091))
- answer the network tests from memory with `FakeRemote` ([#3088](https://github.com/cargo-bins/cargo-binstall/pull/3088))
- *(downloader)* [**breaking**] remove what the traits replaced ([#3080](https://github.com/cargo-bins/cargo-binstall/pull/3080))
- *(fetchers)* [**breaking**] download through `dyn Remote` ([#3079](https://github.com/cargo-bins/cargo-binstall/pull/3079))
- *(registry)* [**breaking**] download through `dyn Remote` ([#3078](https://github.com/cargo-bins/cargo-binstall/pull/3078))
- *(git-repo-api)* [**breaking**] ask through `dyn Remote` ([#3077](https://github.com/cargo-bins/cargo-binstall/pull/3077))
- [**breaking**] git through `Remote::git` ([#3076](https://github.com/cargo-bins/cargo-binstall/pull/3076))
- *(deps)* bump the deps group across 1 directory with 2 updates ([#3067](https://github.com/cargo-bins/cargo-binstall/pull/3067))
- run binstalk's unit tests on Windows ([#3074](https://github.com/cargo-bins/cargo-binstall/pull/3074))
- [**breaking**] read config and credentials through `Fs` ([#3069](https://github.com/cargo-bins/cargo-binstall/pull/3069))
- [**breaking**] write cargo's clones of git indexes with a `WriteDir` ([#3068](https://github.com/cargo-bins/cargo-binstall/pull/3068))
- [**breaking**] write the settings file with a `WriteDir` ([#3065](https://github.com/cargo-bins/cargo-binstall/pull/3065))
- [**breaking**] record installed crates with a `WriteDir` ([#3064](https://github.com/cargo-bins/cargo-binstall/pull/3064))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))
- Use simple-git only in binstalk-downloader ([#3037](https://github.com/cargo-bins/cargo-binstall/pull/3037))
- Report a failed git request like any other ([#3029](https://github.com/cargo-bins/cargo-binstall/pull/3029))
- move sync prefixes out of async state machines ([#3053](https://github.com/cargo-bins/cargo-binstall/pull/3053))
- *(binstalk)* [**breaking**] take `CARGO`, `PATH` and `PATHEXT` in `Options` ([#3016](https://github.com/cargo-bins/cargo-binstall/pull/3016))
- async extraction with block_in_place writes, bins found by fetchers ([#2995](https://github.com/cargo-bins/cargo-binstall/pull/2995))

## [0.34.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.33.0...binstalk-v0.34.0) - 2026-12-20

### Added

- *(openpgp)* check expiry against the package's upload time ([#2940](https://github.com/cargo-bins/cargo-binstall/pull/2940))
- *(sigstore)* keep the trusted roots up to date with TUF ([#2928](https://github.com/cargo-bins/cargo-binstall/pull/2928))
- verify OpenPGP (GnuPG) signatures of packages ([#2827](https://github.com/cargo-bins/cargo-binstall/pull/2827))
- Install bins of one file in the package as symlinks or hard links ([#2930](https://github.com/cargo-bins/cargo-binstall/pull/2930))

### Other

- *(deps)* bump jobslot to 0.3.0 ([#2982](https://github.com/cargo-bins/cargo-binstall/pull/2982))
- return futures directly from async fns that wrap one await ([#2964](https://github.com/cargo-bins/cargo-binstall/pull/2964))
- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- build simple-git without sirocco ([#2956](https://github.com/cargo-bins/cargo-binstall/pull/2956))
- Extract each file to a NamedTempFile, held open until installed ([#2934](https://github.com/cargo-bins/cargo-binstall/pull/2934))

## [0.33.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.32.0...binstalk-v0.33.0) - 2026-12-12

### Added

- verify GitHub artifact attestations of release assets ([#2826](https://github.com/cargo-bins/cargo-binstall/pull/2826))
- verify SSH signatures (sshsig) of packages ([#2822](https://github.com/cargo-bins/cargo-binstall/pull/2822))
- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))
- Add `cfg(binstall_version_at_least = "MAJOR.MINOR")` for overrides ([#2889](https://github.com/cargo-bins/cargo-binstall/pull/2889))

### Fixed

- keep mirror credentials out of errors ([#2906](https://github.com/cargo-bins/cargo-binstall/pull/2906))

### Other

- Store extracted files flat, keep the tree in ExtractedFiles ([#2921](https://github.com/cargo-bins/cargo-binstall/pull/2921))

## [0.32.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.31.0...binstalk-v0.32.0) - 2026-11-28

### Added

- skip downloaded binaries that can't run on this host (glibc version, dynamic musl) ([#2845](https://github.com/cargo-bins/cargo-binstall/pull/2845))
- look for packages named after the binaries inside GhCrateMeta, before QuickInstall ([#2859](https://github.com/cargo-bins/cargo-binstall/pull/2859))
- Download each binary from its own package when pkg-url has `{ bin }` ([#2784](https://github.com/cargo-bins/cargo-binstall/pull/2784))
- Implement `--branch`, `--tag` and `--rev` for `--git` ([#2844](https://github.com/cargo-bins/cargo-binstall/pull/2844))

### Fixed

- record the absolute directory as the source of a `--manifest-path` install ([#2883](https://github.com/cargo-bins/cargo-binstall/pull/2883))
- build from the `--git` repository when falling back to cargo install ([#2874](https://github.com/cargo-bins/cargo-binstall/pull/2874))
- keep credentials out of the install records ([#2884](https://github.com/cargo-bins/cargo-binstall/pull/2884))
- keep tokens out of logs, error messages and --help ([#2872](https://github.com/cargo-bins/cargo-binstall/pull/2872))

### Other

- bump simple-git to 0.3, pass unredacted git URLs on ([#2885](https://github.com/cargo-bins/cargo-binstall/pull/2885))
- compile `resolve_inner` once ([#2871](https://github.com/cargo-bins/cargo-binstall/pull/2871))
- Detect arm64ec-pc-windows-msvc on Windows ARM64 ([#2842](https://github.com/cargo-bins/cargo-binstall/pull/2842))
- Share repository lookups and downloads between crates installed together ([#2839](https://github.com/cargo-bins/cargo-binstall/pull/2839))
- Make Fetcher::find return what it found ([#2851](https://github.com/cargo-bins/cargo-binstall/pull/2851))
- add cargo-binstall logo to README and docs.rs ([#2787](https://github.com/cargo-bins/cargo-binstall/pull/2787))
- skip the .crate download when already installed ([#2819](https://github.com/cargo-bins/cargo-binstall/pull/2819))
- Use the sole top dir of an archive as bin-dir ([#2829](https://github.com/cargo-bins/cargo-binstall/pull/2829))
- Cache per crate in the fetchers, not in binstalk-git-repo-api ([#2813](https://github.com/cargo-bins/cargo-binstall/pull/2813))

## [0.31.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.30.0...binstalk-v0.31.0) - 2026-11-21

### Added

- try the pkg-url of the last install first when updating ([#2800](https://github.com/cargo-bins/cargo-binstall/pull/2800))
- Let `bin-dir` name the dir holding the binaries ([#2783](https://github.com/cargo-bins/cargo-binstall/pull/2783))
- Also try arm64/amd64 for { target-arch } in pkg-url ([#2782](https://github.com/cargo-bins/cargo-binstall/pull/2782))
- Add opt-in `--min-publish-age` cooldown ([#2757](https://github.com/cargo-bins/cargo-binstall/pull/2757))
- add --no-default-features and --all-features for the cargo install fallback ([#2768](https://github.com/cargo-bins/cargo-binstall/pull/2768))
- warn when an installed binary is shadowed in PATH ([#2771](https://github.com/cargo-bins/cargo-binstall/pull/2771))
- symlink aliases for installed binaries ([#2767](https://github.com/cargo-bins/cargo-binstall/pull/2767))

### Fixed

- warn when --git/--manifest-path ignore the version requirement ([#2770](https://github.com/cargo-bins/cargo-binstall/pull/2770))

### Other

- Kill the whole cargo install process tree when binstall is cancelled ([#2765](https://github.com/cargo-bins/cargo-binstall/pull/2765))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))

## [0.30.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.6...binstalk-v0.30.0) - 2026-11-09

### Added

- print release date alongside the version ([#2740](https://github.com/cargo-bins/cargo-binstall/pull/2740))

## [0.29.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.5...binstalk-v0.29.6) - 2026-10-31

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.29.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.4...binstalk-v0.29.5) - 2026-10-23

### Other

- updated the following local packages: detect-targets

## [0.29.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.3...binstalk-v0.29.4) - 2026-10-17

### Fixed

- *(bins)* reject bin names that escape the install dir ([#2712](https://github.com/cargo-bins/cargo-binstall/pull/2712))

## [0.29.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.2...binstalk-v0.29.3) - 2026-10-10

### Other

- updated the following local packages: binstalk-git-repo-api, binstalk-fetchers

## [0.29.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.1...binstalk-v0.29.2) - 2026-10-06

### Other

- updated the following local packages: detect-targets

## [0.29.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.29.0...binstalk-v0.29.1) - 2026-10-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-fetchers, detect-targets, binstalk-bins, binstalk-git-repo-api, binstalk-registry

## [0.29.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.81...binstalk-v0.29.0) - 2026-09-26

### Other

- Add --feature flag for passing down into cargo when falling back to s… ([#2668](https://github.com/cargo-bins/cargo-binstall/pull/2668))

## [0.28.81](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.80...binstalk-v0.28.81) - 2026-09-05

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.80](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.79...binstalk-v0.28.80) - 2026-08-22

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry, detect-targets

## [0.28.79](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.78...binstalk-v0.28.79) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.28.78](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.77...binstalk-v0.28.78) - 2026-07-11

### Fixed

- honour --version for git or local manifest ([#2598](https://github.com/cargo-bins/cargo-binstall/pull/2598))

## [0.28.77](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.76...binstalk-v0.28.77) - 2026-06-20

### Other

- *(deps)* bump the deps group with 2 updates ([#2589](https://github.com/cargo-bins/cargo-binstall/pull/2589))

## [0.28.76](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.75...binstalk-v0.28.76) - 2026-06-06

### Added

- add os-name template variable for pkg-url and bin-dir ([#2570](https://github.com/cargo-bins/cargo-binstall/pull/2570))

### Other

- *(deps)* bump the deps group with 2 updates ([#2566](https://github.com/cargo-bins/cargo-binstall/pull/2566))

## [0.28.75](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.74...binstalk-v0.28.75) - 2026-05-06

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.74](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.73...binstalk-v0.28.74) - 2026-05-02

### Other

- Fix Error message outputs ANSI escape sequences ([#2556](https://github.com/cargo-bins/cargo-binstall/pull/2556))

## [0.28.73](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.72...binstalk-v0.28.73) - 2026-04-13

### Other

- Remove GITHUB_TOKEN and GH_TOKEN when installing from source ([#2533](https://github.com/cargo-bins/cargo-binstall/pull/2533))

## [0.28.72](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.71...binstalk-v0.28.72) - 2026-04-10

### Added

- support `cargo:token` auth for private registries ([#2526](https://github.com/cargo-bins/cargo-binstall/pull/2526))

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.28.71](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.70...binstalk-v0.28.71) - 2026-03-28

### Other

- updated the following local packages: binstalk-registry

## [0.28.70](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.69...binstalk-v0.28.70) - 2026-03-21

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.69](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.68...binstalk-v0.28.69) - 2026-03-07

### Other

- updated the following local packages: detect-targets

## [0.28.68](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.67...binstalk-v0.28.68) - 2026-02-28

### Other

- *(deps)* bump the deps group with 2 updates ([#2491](https://github.com/cargo-bins/cargo-binstall/pull/2491))

## [0.28.67](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.66...binstalk-v0.28.67) - 2026-02-13

### Other

- updated the following local packages: binstalk-downloader, binstalk-fetchers, cargo-toml-workspace, binstalk-registry, detect-targets, binstalk-git-repo-api

## [0.28.66](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.65...binstalk-v0.28.66) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.28.65](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.64...binstalk-v0.28.65) - 2026-01-23

### Added

- Support `cfg` expressions for overrides. ([#2435](https://github.com/cargo-bins/cargo-binstall/pull/2435))

## [0.28.64](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.63...binstalk-v0.28.64) - 2026-01-18

### Other

- Error if  --install-path is passed when building from source ([#2430](https://github.com/cargo-bins/cargo-binstall/pull/2430))
- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))

## [0.28.63](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.62...binstalk-v0.28.63) - 2025-12-27

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.62](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.61...binstalk-v0.28.62) - 2025-12-22

### Other

- updated the following local packages: detect-targets

## [0.28.61](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.60...binstalk-v0.28.61) - 2025-12-20

### Other

- Replace doc_auto_cfg with doc_cfg ([#2402](https://github.com/cargo-bins/cargo-binstall/pull/2402))

## [0.28.60](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.59...binstalk-v0.28.60) - 2025-12-12

### Other

- updated the following local packages: detect-targets

## [0.28.59](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.58...binstalk-v0.28.59) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [0.28.58](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.57...binstalk-v0.28.58) - 2025-11-23

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.57](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.56...binstalk-v0.28.57) - 2025-11-21

### Fixed

- Don't send reports when telemetry is disabled ([#2373](https://github.com/cargo-bins/cargo-binstall/pull/2373))

## [0.28.56](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.55...binstalk-v0.28.56) - 2025-11-15

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-fetchers, detect-targets, binstalk-bins, binstalk-git-repo-api, binstalk-registry

## [0.28.55](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.54...binstalk-v0.28.55) - 2025-11-09

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.54](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.53...binstalk-v0.28.54) - 2025-11-05

### Other

- updated the following local packages: binstalk-bins

## [0.28.53](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.52...binstalk-v0.28.53) - 2025-11-02

### Other

- updated the following local packages: detect-targets

## [0.28.52](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.51...binstalk-v0.28.52) - 2025-11-01

### Other

- updated the following local packages: detect-targets

## [0.28.51](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.50...binstalk-v0.28.51) - 2025-10-25

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.50](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.49...binstalk-v0.28.50) - 2025-10-24

### Other

- *(lints)* introduce typos-cli config in `Cargo.toml` and handle typos ([#2337](https://github.com/cargo-bins/cargo-binstall/pull/2337))

## [0.28.49](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.48...binstalk-v0.28.49) - 2025-10-10

### Other

- updated the following local packages: detect-targets

## [0.28.48](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.47...binstalk-v0.28.48) - 2025-09-26

### Other

- updated the following local packages: detect-targets

## [0.28.47](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.46...binstalk-v0.28.47) - 2025-09-14

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.46](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.45...binstalk-v0.28.46) - 2025-09-06

### Other

- updated the following local packages: detect-targets, binstalk-bins

## [0.28.45](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.44...binstalk-v0.28.45) - 2025-08-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.44](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.43...binstalk-v0.28.44) - 2025-08-30

### Other

- updated the following local packages: detect-targets

## [0.28.43](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.42...binstalk-v0.28.43) - 2025-08-24

### Other

- updated the following local packages: detect-targets

## [0.28.42](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.41...binstalk-v0.28.42) - 2025-08-22

### Other

- updated the following local packages: detect-targets

## [0.28.41](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.40...binstalk-v0.28.41) - 2025-08-09

### Other

- updated the following local packages: detect-targets

## [0.28.40](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.39...binstalk-v0.28.40) - 2025-08-01

### Other

- updated the following local packages: detect-targets

## [0.28.39](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.38...binstalk-v0.28.39) - 2025-07-25

### Other

- *(deps)* bump tokio from 1.46.0 to 1.46.1 in the deps group ([#2222](https://github.com/cargo-bins/cargo-binstall/pull/2222))

## [0.28.38](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.37...binstalk-v0.28.38) - 2025-06-22

### Other

- updated the following local packages: detect-targets

## [0.28.37](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.36...binstalk-v0.28.37) - 2025-06-21

### Fixed

- Skip binaries user didn't request ([#2199](https://github.com/cargo-bins/cargo-binstall/pull/2199))

### Other

- check --version and $crate@$version conflict in cargo-binstall ([#2201](https://github.com/cargo-bins/cargo-binstall/pull/2201))

## [0.28.36](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.35...binstalk-v0.28.36) - 2025-06-10

### Other

- Add a `--bin` argument to mirror `cargo install --bin`. ([#2189](https://github.com/cargo-bins/cargo-binstall/pull/2189))

## [0.28.35](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.34...binstalk-v0.28.35) - 2025-06-06

### Fixed

- fix updating of installed crates manifest on custom sparse registry ([#2178](https://github.com/cargo-bins/cargo-binstall/pull/2178))

## [0.28.34](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.33...binstalk-v0.28.34) - 2025-05-30

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.33](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.32...binstalk-v0.28.33) - 2025-05-16

### Other

- Upgrade transitive dependencies ([#2154](https://github.com/cargo-bins/cargo-binstall/pull/2154))

## [0.28.32](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.31...binstalk-v0.28.32) - 2025-05-07

### Other

- updated the following local packages: detect-targets

## [0.28.31](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.30...binstalk-v0.28.31) - 2025-04-05

### Other

- updated the following local packages: binstalk-downloader, detect-targets, binstalk-git-repo-api, binstalk-fetchers, binstalk-registry

## [0.28.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.29...binstalk-v0.28.30) - 2025-03-19

### Other

- Use zlib-rs for gitoxide and avoid pulling in zlib-ng ([#2099](https://github.com/cargo-bins/cargo-binstall/pull/2099))

## [0.28.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.28...binstalk-v0.28.29) - 2025-03-15

### Other

- *(deps)* bump tokio from 1.43.0 to 1.44.0 in the deps group ([#2079](https://github.com/cargo-bins/cargo-binstall/pull/2079))

## [0.28.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.27...binstalk-v0.28.28) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.28.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.26...binstalk-v0.28.27) - 2025-02-28

### Other

- Use flate2/zlib-rs for dev/release build ([#2068](https://github.com/cargo-bins/cargo-binstall/pull/2068))

## [0.28.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.25...binstalk-v0.28.26) - 2025-02-22

### Other

- updated the following local packages: detect-targets

## [0.28.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.24...binstalk-v0.28.25) - 2025-02-15

### Other

- updated the following local packages: detect-targets

## [0.28.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.23...binstalk-v0.28.24) - 2025-02-11

### Other

- *(deps)* bump the deps group with 2 updates (#2044)

## [0.28.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.22...binstalk-v0.28.23) - 2025-02-04

### Other

- update Cargo.lock dependencies

## [0.28.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.21...binstalk-v0.28.22) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.28.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.20...binstalk-v0.28.21) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.28.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.19...binstalk-v0.28.20) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.28.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.18...binstalk-v0.28.19) - 2025-01-04

### Other

- *(deps)* bump the deps group with 2 updates (#2010)

## [0.28.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.17...binstalk-v0.28.18) - 2024-12-28

### Other

- updated the following local packages: detect-targets

## [0.28.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.16...binstalk-v0.28.17) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.28.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.15...binstalk-v0.28.16) - 2024-12-07

### Other

- *(deps)* bump the deps group with 3 updates ([#1993](https://github.com/cargo-bins/cargo-binstall/pull/1993))

## [0.28.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.14...binstalk-v0.28.15) - 2024-11-29

### Other

- updated the following local packages: binstalk-fetchers, detect-targets

## [0.28.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.13...binstalk-v0.28.14) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.28.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.12...binstalk-v0.28.13) - 2024-11-18

### Other

- updated the following local packages: detect-targets

## [0.28.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.11...binstalk-v0.28.12) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.28.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.10...binstalk-v0.28.11) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.28.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.9...binstalk-v0.28.10) - 2024-11-02

### Other

- updated the following local packages: binstalk-bins, binstalk-downloader, detect-targets

## [0.28.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.8...binstalk-v0.28.9) - 2024-10-25

### Other

- updated the following local packages: detect-targets

## [0.28.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.7...binstalk-v0.28.8) - 2024-10-12

### Other

- updated the following local packages: binstalk-git-repo-api

## [0.28.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.6...binstalk-v0.28.7) - 2024-10-12

### Other

- updated the following local packages: detect-targets

## [0.28.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.5...binstalk-v0.28.6) - 2024-10-04

### Other

- updated the following local packages: detect-targets

## [0.28.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.4...binstalk-v0.28.5) - 2024-09-22

### Other

- updated the following local packages: detect-targets

## [0.28.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.3...binstalk-v0.28.4) - 2024-09-11

### Other

- report to new stats server (with status) ([#1912](https://github.com/cargo-bins/cargo-binstall/pull/1912))

## [0.28.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.2...binstalk-v0.28.3) - 2024-09-06

### Other
- Send telemetry report to quickinstall if no pre-built is found ([#1905](https://github.com/cargo-bins/cargo-binstall/pull/1905))

## [0.28.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.1...binstalk-v0.28.2) - 2024-08-25

### Other
- updated the following local packages: detect-targets

## [0.28.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.28.0...binstalk-v0.28.1) - 2024-08-12

### Other
- updated the following local packages: binstalk-downloader

## [0.28.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.27.1...binstalk-v0.27.2) - 2024-08-10

### Other
- updated the following local packages: binstalk-types, binstalk-downloader, detect-targets

## [0.27.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-v0.27.0...binstalk-v0.27.1) - 2024-08-04

### Other
- Add `--maximum-resolution-timeout` ([#1862](https://github.com/cargo-bins/cargo-binstall/pull/1862))
