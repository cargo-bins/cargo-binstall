# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.17.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.16.0...binstalk-registry-v0.17.0) - 2027-01-01

### Added

- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))
- *(bin)* send git's requests with the same HTTP client ([#3018](https://github.com/cargo-bins/cargo-binstall/pull/3018))
- *(downloader)* read tar with tar-framing, expand pax 1.0 sparse files ([#2999](https://github.com/cargo-bins/cargo-binstall/pull/2999))

### Fixed

- build the crate at `--manifest-path`, not the one in the registry ([#3141](https://github.com/cargo-bins/cargo-binstall/pull/3141))
- keep the case of the crate name in `{prefix}` of a `dl` url ([#3142](https://github.com/cargo-bins/cargo-binstall/pull/3142))
- *(binstalk-registry)* [**breaking**] stop waiting for cargo's lock on Ctrl-C ([#3058](https://github.com/cargo-bins/cargo-binstall/pull/3058))
- redact urls in the logs and errors of pkg-url, repository and registry ([#3045](https://github.com/cargo-bins/cargo-binstall/pull/3045))
- keep the manifest and repository credentials out of the log ([#3051](https://github.com/cargo-bins/cargo-binstall/pull/3051))
- clearer errors, logs and --help ([#3050](https://github.com/cargo-bins/cargo-binstall/pull/3050))

### Other

- clone and read the manifest in one blocking task ([#3148](https://github.com/cargo-bins/cargo-binstall/pull/3148))
- [**breaking**] pick the exit code of a failed registry in the binary, 69 for HTTP ([#3145](https://github.com/cargo-bins/cargo-binstall/pull/3145))
- [**breaking**] make `FoundCrate` a struct instead of a trait ([#3143](https://github.com/cargo-bins/cargo-binstall/pull/3143))
- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- [**breaking**] make the registry a trait ([#3139](https://github.com/cargo-bins/cargo-binstall/pull/3139))
- *(registry)* [**breaking**] one `Registry` type ([#3137](https://github.com/cargo-bins/cargo-binstall/pull/3137))
- *(downloader)* [**breaking**] one `ClientBuilder` to make a `Client` ([#3135](https://github.com/cargo-bins/cargo-binstall/pull/3135))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- *(bin)* wait for what is uncancellable on exit ([#3110](https://github.com/cargo-bins/cargo-binstall/pull/3110))
- *(registry)* [**breaking**] remove `fetch_crate_cratesio_api` ([#3089](https://github.com/cargo-bins/cargo-binstall/pull/3089))
- answer the network tests from memory with `FakeRemote` ([#3088](https://github.com/cargo-bins/cargo-binstall/pull/3088))
- *(registry)* [**breaking**] download through `dyn Remote` ([#3078](https://github.com/cargo-bins/cargo-binstall/pull/3078))
- [**breaking**] git through `Remote::git` ([#3076](https://github.com/cargo-bins/cargo-binstall/pull/3076))
- [**breaking**] write cargo's clones of git indexes with a `WriteDir` ([#3068](https://github.com/cargo-bins/cargo-binstall/pull/3068))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))
- Report a failed git request like any other ([#3029](https://github.com/cargo-bins/cargo-binstall/pull/3029))

## [0.16.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.15.0...binstalk-registry-v0.16.0) - 2026-12-20

### Other

- return futures directly from async fns that wrap one await ([#2964](https://github.com/cargo-bins/cargo-binstall/pull/2964))
- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- build simple-git without sirocco ([#2956](https://github.com/cargo-bins/cargo-binstall/pull/2956))
- *(manifests)* [**breaking**] read and write TOML with toml instead of toml_edit ([#2949](https://github.com/cargo-bins/cargo-binstall/pull/2949))
- [**breaking**] DataVerifier only takes the data in; signatures verify in one extract_verified() ([#2944](https://github.com/cargo-bins/cargo-binstall/pull/2944))

## [0.15.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.14.0...binstalk-registry-v0.15.0) - 2026-12-12

### Added

- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))
- `--mirror FROM=TO` to send requests for a url prefix to a mirror ([#2894](https://github.com/cargo-bins/cargo-binstall/pull/2894))

### Fixed

- keep mirror credentials out of errors ([#2906](https://github.com/cargo-bins/cargo-binstall/pull/2906))

### Other

- expect `<redacted>` in GitUrl Display since simple-git 0.3.2 ([#2933](https://github.com/cargo-bins/cargo-binstall/pull/2933))
- build the registry token header once, not per request ([#2904](https://github.com/cargo-bins/cargo-binstall/pull/2904))

## [0.14.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.13.0...binstalk-registry-v0.14.0) - 2026-11-28

### Added

- share cargo's git registry index clones instead of cloning every run ([#2832](https://github.com/cargo-bins/cargo-binstall/pull/2832))

### Fixed

- report a crate name that differs in case as not found ([#2881](https://github.com/cargo-bins/cargo-binstall/pull/2881))
- keep credentials out of the install records ([#2884](https://github.com/cargo-bins/cargo-binstall/pull/2884))
- keep tokens out of logs, error messages and --help ([#2872](https://github.com/cargo-bins/cargo-binstall/pull/2872))

### Other

- a git index keeps its credentials for cargo install ([#2878](https://github.com/cargo-bins/cargo-binstall/pull/2878))
- bump simple-git to 0.3, pass unredacted git URLs on ([#2885](https://github.com/cargo-bins/cargo-binstall/pull/2885))
- compile `resolve_inner` once ([#2871](https://github.com/cargo-bins/cargo-binstall/pull/2871))
- skip the .crate download when already installed ([#2819](https://github.com/cargo-bins/cargo-binstall/pull/2819))

## [0.13.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.13...binstalk-registry-v0.13.0) - 2026-11-21

### Added

- Add opt-in `--min-publish-age` cooldown ([#2757](https://github.com/cargo-bins/cargo-binstall/pull/2757))

### Other

- Use a local git index in binstalk-registry's git registry test ([#2793](https://github.com/cargo-bins/cargo-binstall/pull/2793))
- Use a local git index in registries.sh, record git registries as registry+ ([#2789](https://github.com/cargo-bins/cargo-binstall/pull/2789))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))

## [0.12.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.12...binstalk-registry-v0.12.13) - 2026-11-09

### Added

- print release date alongside the version ([#2740](https://github.com/cargo-bins/cargo-binstall/pull/2740))

### Fixed

- *(binstalk-registry)* fix `doc_cfg` feature name typo breaking docs.rs build ([#2741](https://github.com/cargo-bins/cargo-binstall/pull/2741))

## [0.12.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.11...binstalk-registry-v0.12.12) - 2026-10-31

### Other

- updated the following local packages: binstalk-downloader

## [0.12.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.10...binstalk-registry-v0.12.11) - 2026-10-17

### Added

- add --dns to select the DNS resolver at runtime ([#2709](https://github.com/cargo-bins/cargo-binstall/pull/2709))

## [0.12.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.9...binstalk-registry-v0.12.10) - 2026-10-02

### Other

- updated the following local packages: normalize-path, binstalk-downloader

## [0.12.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.8...binstalk-registry-v0.12.9) - 2026-09-26

### Other

- updated the following local packages: binstalk-downloader

## [0.12.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.7...binstalk-registry-v0.12.8) - 2026-09-05

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.12.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.6...binstalk-registry-v0.12.7) - 2026-08-22

### Added

- add --allow-insecure-http to permit plaintext HTTP ([#2635](https://github.com/cargo-bins/cargo-binstall/pull/2635))

## [0.12.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.5...binstalk-registry-v0.12.6) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.12.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.4...binstalk-registry-v0.12.5) - 2026-07-11

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, cargo-toml-workspace

## [0.12.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.3...binstalk-registry-v0.12.4) - 2026-06-20

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.12.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.2...binstalk-registry-v0.12.3) - 2026-06-06

### Other

- *(deps)* bump the deps group with 2 updates ([#2566](https://github.com/cargo-bins/cargo-binstall/pull/2566))

## [0.12.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.1...binstalk-registry-v0.12.2) - 2026-05-06

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.12.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.12.0...binstalk-registry-v0.12.1) - 2026-05-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.12.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.39...binstalk-registry-v0.12.0) - 2026-04-10

### Added

- support `cargo:token` auth for private registries ([#2526](https://github.com/cargo-bins/cargo-binstall/pull/2526))

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.11.39](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.38...binstalk-registry-v0.11.39) - 2026-03-28

### Other

- *(deps)* bump the deps group with 2 updates ([#2518](https://github.com/cargo-bins/cargo-binstall/pull/2518))

## [0.11.38](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.37...binstalk-registry-v0.11.38) - 2026-03-21

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.37](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.36...binstalk-registry-v0.11.37) - 2026-02-28

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader

## [0.11.36](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.35...binstalk-registry-v0.11.36) - 2026-02-13

### Other

- *(deps)* bump the deps group with 2 updates ([#2483](https://github.com/cargo-bins/cargo-binstall/pull/2483))

## [0.11.35](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.34...binstalk-registry-v0.11.35) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.11.34](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.33...binstalk-registry-v0.11.34) - 2026-01-23

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader

## [0.11.33](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.32...binstalk-registry-v0.11.33) - 2026-01-18

### Other

- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))

## [0.11.32](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.31...binstalk-registry-v0.11.32) - 2025-12-27

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.31](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.30...binstalk-registry-v0.11.31) - 2025-12-20

### Other

- *(deps)* bump toml_edit from 0.23.10+spec-1.0.0 to 0.24.0+spec-1.1.0 in the deps group ([#2404](https://github.com/cargo-bins/cargo-binstall/pull/2404))
- Replace doc_auto_cfg with doc_cfg ([#2402](https://github.com/cargo-bins/cargo-binstall/pull/2402))

## [0.11.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.29...binstalk-registry-v0.11.30) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [0.11.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.28...binstalk-registry-v0.11.29) - 2025-11-23

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.27...binstalk-registry-v0.11.28) - 2025-11-15

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader

## [0.11.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.26...binstalk-registry-v0.11.27) - 2025-11-09

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.25...binstalk-registry-v0.11.26) - 2025-10-25

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.24...binstalk-registry-v0.11.25) - 2025-10-24

### Other

- *(lints)* introduce typos-cli config in `Cargo.toml` and handle typos ([#2337](https://github.com/cargo-bins/cargo-binstall/pull/2337))

## [0.11.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.23...binstalk-registry-v0.11.24) - 2025-09-14

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.22...binstalk-registry-v0.11.23) - 2025-08-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.21...binstalk-registry-v0.11.22) - 2025-07-25

### Other

- *(deps)* bump the deps group with 2 updates ([#2227](https://github.com/cargo-bins/cargo-binstall/pull/2227))
- *(deps)* bump tokio from 1.46.0 to 1.46.1 in the deps group ([#2222](https://github.com/cargo-bins/cargo-binstall/pull/2222))

## [0.11.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.20...binstalk-registry-v0.11.21) - 2025-06-06

### Fixed

- fix updating of installed crates manifest on custom sparse registry ([#2178](https://github.com/cargo-bins/cargo-binstall/pull/2178))

## [0.11.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.19...binstalk-registry-v0.11.20) - 2025-05-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.18...binstalk-registry-v0.11.19) - 2025-05-16

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.17...binstalk-registry-v0.11.18) - 2025-04-05

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.16...binstalk-registry-v0.11.17) - 2025-03-19

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.15...binstalk-registry-v0.11.16) - 2025-03-15

### Other

- *(deps)* bump the deps group with 2 updates ([#2084](https://github.com/cargo-bins/cargo-binstall/pull/2084))
- *(deps)* bump tokio from 1.43.0 to 1.44.0 in the deps group ([#2079](https://github.com/cargo-bins/cargo-binstall/pull/2079))

## [0.11.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.14...binstalk-registry-v0.11.15) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.11.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.13...binstalk-registry-v0.11.14) - 2025-02-28

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.12...binstalk-registry-v0.11.13) - 2025-02-11

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader

## [0.11.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.11...binstalk-registry-v0.11.12) - 2025-02-04

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.10...binstalk-registry-v0.11.11) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.11.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.9...binstalk-registry-v0.11.10) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.11.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.8...binstalk-registry-v0.11.9) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.11.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.7...binstalk-registry-v0.11.8) - 2025-01-04

### Other

- *(deps)* bump the deps group with 2 updates (#2010)

## [0.11.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.6...binstalk-registry-v0.11.7) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.11.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.5...binstalk-registry-v0.11.6) - 2024-12-07

### Other

- updated the following local packages: cargo-toml-workspace

## [0.11.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.4...binstalk-registry-v0.11.5) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.11.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.3...binstalk-registry-v0.11.4) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.11.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.2...binstalk-registry-v0.11.3) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.11.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.1...binstalk-registry-v0.11.2) - 2024-11-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.11.0...binstalk-registry-v0.11.1) - 2024-08-12

### Other
- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.11.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-registry-v0.10.0...binstalk-registry-v0.11.0) - 2024-08-10

### Other
- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader
