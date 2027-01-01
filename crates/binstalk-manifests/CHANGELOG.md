# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.21.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.20.0...binstalk-manifests-v0.21.0) - 2027-01-01

### Added

- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))
- *(bin)* honour more of Cargo's http and net config ([#3013](https://github.com/cargo-bins/cargo-binstall/pull/3013))

### Fixed

- warn if crates installed together have the same bin ([#3108](https://github.com/cargo-bins/cargo-binstall/pull/3108))
- install the bins given with --bin if only others are installed ([#3104](https://github.com/cargo-bins/cargo-binstall/pull/3104))
- remove the bins an update no longer has, keep record of the others ([#3103](https://github.com/cargo-bins/cargo-binstall/pull/3103))
- [**breaking**] keep the manifests as they are if the disk is full ([#3073](https://github.com/cargo-bins/cargo-binstall/pull/3073))
- *(binstalk)* [**breaking**] make `cargo install` respect `build.jobs` ([#3048](https://github.com/cargo-bins/cargo-binstall/pull/3048))
- [**breaking**] write nothing to the install root in a dry run ([#3014](https://github.com/cargo-bins/cargo-binstall/pull/3014))

### Other

- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- [**breaking**] put what only `cargo install` needs in `CargoInstall` ([#3136](https://github.com/cargo-bins/cargo-binstall/pull/3136))
- [**breaking**] remove old bins in `Manifests::update` ([#3133](https://github.com/cargo-bins/cargo-binstall/pull/3133))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- move removing old bins to binstalk-manifests ([#3117](https://github.com/cargo-bins/cargo-binstall/pull/3117))
- *(manifests)* check the netrc parser against curl's ([#3121](https://github.com/cargo-bins/cargo-binstall/pull/3121))
- *(types)* [**breaking**] drop `TempPath::persist` and `persist_noclobber` ([#3105](https://github.com/cargo-bins/cargo-binstall/pull/3105))
- [**breaking**] read config and credentials through `Fs` ([#3069](https://github.com/cargo-bins/cargo-binstall/pull/3069))
- [**breaking**] write the settings file with a `WriteDir` ([#3065](https://github.com/cargo-bins/cargo-binstall/pull/3065))
- [**breaking**] record installed crates with a `WriteDir` ([#3064](https://github.com/cargo-bins/cargo-binstall/pull/3064))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))

## [0.20.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.15...binstalk-manifests-v0.20.0) - 2026-12-20

### Other

- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- *(manifests)* [**breaking**] read and write TOML with toml instead of toml_edit ([#2949](https://github.com/cargo-bins/cargo-binstall/pull/2949))

## [0.19.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.14...binstalk-manifests-v0.19.15) - 2026-12-12

### Added

- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))
- `--mirror FROM=TO` to send requests for a url prefix to a mirror ([#2894](https://github.com/cargo-bins/cargo-binstall/pull/2894))

### Fixed

- netrc skips tokens it doesn't know, as curl does ([#2903](https://github.com/cargo-bins/cargo-binstall/pull/2903))

### Other

- move Settings into binstalk-manifests ([#2905](https://github.com/cargo-bins/cargo-binstall/pull/2905))

## [0.19.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.13...binstalk-manifests-v0.19.14) - 2026-11-28

### Fixed

- resolve relative paths in Cargo's config like Cargo does ([#2882](https://github.com/cargo-bins/cargo-binstall/pull/2882))
- *(binstalk-manifests)* keep trailing `)` in .crates.toml source urls ([#2850](https://github.com/cargo-bins/cargo-binstall/pull/2850))

## [0.19.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.12...binstalk-manifests-v0.19.13) - 2026-11-21

### Added

- try the pkg-url of the last install first when updating ([#2800](https://github.com/cargo-bins/cargo-binstall/pull/2800))
- *(manifests)* keep .crates2.json in sync with .crates.toml ([#2786](https://github.com/cargo-bins/cargo-binstall/pull/2786))

### Fixed

- only hold the manifest lock while installing ([#2799](https://github.com/cargo-bins/cargo-binstall/pull/2799))

### Other

- Replace beef::Cow with std::borrow::Cow ([#2763](https://github.com/cargo-bins/cargo-binstall/pull/2763))
- Replace merge derive with hand-written impls ([#2754](https://github.com/cargo-bins/cargo-binstall/pull/2754))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))

## [0.19.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.11...binstalk-manifests-v0.19.12) - 2026-11-09

### Other

- updated the following local packages: detect-targets

## [0.19.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.10...binstalk-manifests-v0.19.11) - 2026-10-23

### Other

- updated the following local packages: detect-targets

## [0.19.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.9...binstalk-manifests-v0.19.10) - 2026-10-17

### Other

- updated the following local packages: detect-targets

## [0.19.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.8...binstalk-manifests-v0.19.9) - 2026-10-06

### Fixed

- *(manifests)* parse sparse+ sources in .crates.toml ([#2696](https://github.com/cargo-bins/cargo-binstall/pull/2696))

## [0.19.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.7...binstalk-manifests-v0.19.8) - 2026-10-02

### Added

- *(cli)* add --list and --prune to inspect and reconcile manifests ([#2677](https://github.com/cargo-bins/cargo-binstall/pull/2677))

## [0.19.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.6...binstalk-manifests-v0.19.7) - 2026-09-26

### Other

- updated the following local packages: detect-targets

## [0.19.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.5...binstalk-manifests-v0.19.6) - 2026-09-05

### Other

- updated the following local packages: detect-targets

## [0.19.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.4...binstalk-manifests-v0.19.5) - 2026-08-22

### Other

- updated the following local packages: detect-targets

## [0.19.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.3...binstalk-manifests-v0.19.4) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.19.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.2...binstalk-manifests-v0.19.3) - 2026-07-11

### Other

- updated the following local packages: detect-targets

## [0.19.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.1...binstalk-manifests-v0.19.2) - 2026-06-20

### Other

- updated the following local packages: detect-targets

## [0.19.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.19.0...binstalk-manifests-v0.19.1) - 2026-06-06

### Other

- updated the following local packages: detect-targets

## [0.19.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.18.0...binstalk-manifests-v0.19.0) - 2026-05-02

### Added

- Support cargo config.toml include field ([#2531](https://github.com/cargo-bins/cargo-binstall/pull/2531))

## [0.18.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.30...binstalk-manifests-v0.18.0) - 2026-04-10

### Added

- support `cargo:token` auth for private registries ([#2526](https://github.com/cargo-bins/cargo-binstall/pull/2526))

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.17.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.29...binstalk-manifests-v0.17.30) - 2026-03-21

### Other

- updated the following local packages: detect-targets

## [0.17.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.28...binstalk-manifests-v0.17.29) - 2026-03-07

### Other

- updated the following local packages: detect-targets

## [0.17.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.27...binstalk-manifests-v0.17.28) - 2026-02-28

### Other

- updated the following local packages: binstalk-types, detect-targets

## [0.17.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.26...binstalk-manifests-v0.17.27) - 2026-02-13

### Other

- *(deps)* bump the deps group with 2 updates ([#2483](https://github.com/cargo-bins/cargo-binstall/pull/2483))

## [0.17.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.25...binstalk-manifests-v0.17.26) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.17.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.24...binstalk-manifests-v0.17.25) - 2026-01-23

### Other

- updated the following local packages: binstalk-types, detect-targets

## [0.17.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.23...binstalk-manifests-v0.17.24) - 2026-01-18

### Other

- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))

## [0.17.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.22...binstalk-manifests-v0.17.23) - 2025-12-27

### Other

- updated the following local packages: detect-targets

## [0.17.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.21...binstalk-manifests-v0.17.22) - 2025-12-22

### Other

- updated the following local packages: detect-targets

## [0.17.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.20...binstalk-manifests-v0.17.21) - 2025-12-20

### Other

- *(deps)* bump toml_edit from 0.23.10+spec-1.0.0 to 0.24.0+spec-1.1.0 in the deps group ([#2404](https://github.com/cargo-bins/cargo-binstall/pull/2404))

## [0.17.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.19...binstalk-manifests-v0.17.20) - 2025-12-12

### Other

- updated the following local packages: detect-targets

## [0.17.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.18...binstalk-manifests-v0.17.19) - 2025-12-05

### Other

- updated the following local packages: detect-targets

## [0.17.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.17...binstalk-manifests-v0.17.18) - 2025-11-23

### Other

- updated the following local packages: detect-targets

## [0.17.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.16...binstalk-manifests-v0.17.17) - 2025-11-21

### Other

- updated the following local packages: detect-targets

## [0.17.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.15...binstalk-manifests-v0.17.16) - 2025-11-15

### Other

- support replace-with field for registry ([#2370](https://github.com/cargo-bins/cargo-binstall/pull/2370))

## [0.17.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.14...binstalk-manifests-v0.17.15) - 2025-11-09

### Other

- updated the following local packages: detect-targets

## [0.17.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.13...binstalk-manifests-v0.17.14) - 2025-11-02

### Other

- updated the following local packages: detect-targets, fs-lock

## [0.17.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.12...binstalk-manifests-v0.17.13) - 2025-11-01

### Other

- updated the following local packages: detect-targets, fs-lock

## [0.17.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.11...binstalk-manifests-v0.17.12) - 2025-10-24

### Other

- updated the following local packages: binstalk-types, detect-targets

## [0.17.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.10...binstalk-manifests-v0.17.11) - 2025-10-10

### Other

- updated the following local packages: detect-targets

## [0.17.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.9...binstalk-manifests-v0.17.10) - 2025-09-26

### Other

- updated the following local packages: detect-targets

## [0.17.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.8...binstalk-manifests-v0.17.9) - 2025-09-14

### Other

- updated the following local packages: detect-targets

## [0.17.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.7...binstalk-manifests-v0.17.8) - 2025-09-06

### Other

- updated the following local packages: detect-targets

## [0.17.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.6...binstalk-manifests-v0.17.7) - 2025-08-30

### Other

- updated the following local packages: detect-targets

## [0.17.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.5...binstalk-manifests-v0.17.6) - 2025-08-24

### Other

- updated the following local packages: detect-targets

## [0.17.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.4...binstalk-manifests-v0.17.5) - 2025-08-22

### Added

- confirm on the first time using quickinstall ([#2223](https://github.com/cargo-bins/cargo-binstall/pull/2223))

## [0.17.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.3...binstalk-manifests-v0.17.4) - 2025-08-09

### Other

- updated the following local packages: detect-targets, fs-lock

## [0.17.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.2...binstalk-manifests-v0.17.3) - 2025-08-01

### Other

- updated the following local packages: detect-targets

## [0.17.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.1...binstalk-manifests-v0.17.2) - 2025-07-25

### Other

- *(deps)* bump the deps group with 2 updates ([#2227](https://github.com/cargo-bins/cargo-binstall/pull/2227))


## [0.17.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.17.0...binstalk-manifests-v0.17.1) - 2025-06-22

### Other

- updated the following local packages: detect-targets

## [0.17.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.16.1...binstalk-manifests-v0.17.0) - 2025-06-21

### Fixed

- Rm uninstalled crates from binstall/crates-v1.json ([#2197](https://github.com/cargo-bins/cargo-binstall/pull/2197))

## [0.16.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.16.0...binstalk-manifests-v0.16.1) - 2025-06-10

### Other

- updated the following local packages: detect-targets

## [0.16.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.31...binstalk-manifests-v0.16.0) - 2025-06-06

### Fixed

- fix updating of installed crates manifest on custom sparse registry ([#2178](https://github.com/cargo-bins/cargo-binstall/pull/2178))

### Other

- Optimize CratesToml ([#2186](https://github.com/cargo-bins/cargo-binstall/pull/2186))

## [0.15.31](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.30...binstalk-manifests-v0.15.31) - 2025-05-30

### Other

- updated the following local packages: detect-targets

## [0.15.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.29...binstalk-manifests-v0.15.30) - 2025-05-16

### Other

- updated the following local packages: detect-targets

## [0.15.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.28...binstalk-manifests-v0.15.29) - 2025-05-07

### Other

- updated the following local packages: detect-targets

## [0.15.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.27...binstalk-manifests-v0.15.28) - 2025-04-05

### Other

- Fix clippy lints ([#2111](https://github.com/cargo-bins/cargo-binstall/pull/2111))

## [0.15.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.26...binstalk-manifests-v0.15.27) - 2025-03-19

### Other

- updated the following local packages: detect-targets, fs-lock

## [0.15.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.25...binstalk-manifests-v0.15.26) - 2025-03-15

### Other

- updated the following local packages: detect-targets

## [0.15.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.24...binstalk-manifests-v0.15.25) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.15.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.23...binstalk-manifests-v0.15.24) - 2025-02-28

### Other

- updated the following local packages: detect-targets

## [0.15.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.22...binstalk-manifests-v0.15.23) - 2025-02-22

### Other

- Log when FileLock::drop fails to unlock file ([#2064](https://github.com/cargo-bins/cargo-binstall/pull/2064))

## [0.15.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.21...binstalk-manifests-v0.15.22) - 2025-02-15

### Other

- updated the following local packages: detect-targets

## [0.15.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.20...binstalk-manifests-v0.15.21) - 2025-02-11

### Other

- updated the following local packages: binstalk-types, detect-targets

## [0.15.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.19...binstalk-manifests-v0.15.20) - 2025-02-04

### Other

- updated the following local packages: detect-targets

## [0.15.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.18...binstalk-manifests-v0.15.19) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.15.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.17...binstalk-manifests-v0.15.18) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.15.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.16...binstalk-manifests-v0.15.17) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.15.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.15...binstalk-manifests-v0.15.16) - 2025-01-04

### Other

- updated the following local packages: detect-targets

## [0.15.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.14...binstalk-manifests-v0.15.15) - 2024-12-28

### Other

- updated the following local packages: detect-targets

## [0.15.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.13...binstalk-manifests-v0.15.14) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.15.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.12...binstalk-manifests-v0.15.13) - 2024-12-07

### Other

- updated the following local packages: detect-targets, fs-lock

## [0.15.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.11...binstalk-manifests-v0.15.12) - 2024-11-29

### Other

- updated the following local packages: detect-targets

## [0.15.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.10...binstalk-manifests-v0.15.11) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.15.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.9...binstalk-manifests-v0.15.10) - 2024-11-18

### Other

- updated the following local packages: detect-targets

## [0.15.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.8...binstalk-manifests-v0.15.9) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.15.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.7...binstalk-manifests-v0.15.8) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.15.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.6...binstalk-manifests-v0.15.7) - 2024-11-02

### Other

- updated the following local packages: detect-targets

## [0.15.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.5...binstalk-manifests-v0.15.6) - 2024-10-25

### Other

- updated the following local packages: detect-targets

## [0.15.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.4...binstalk-manifests-v0.15.5) - 2024-10-12

### Other

- updated the following local packages: detect-targets, fs-lock

## [0.15.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.3...binstalk-manifests-v0.15.4) - 2024-10-04

### Other

- updated the following local packages: detect-targets

## [0.15.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.2...binstalk-manifests-v0.15.3) - 2024-09-22

### Other

- updated the following local packages: detect-targets

## [0.15.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.1...binstalk-manifests-v0.15.2) - 2024-09-06

### Other
- updated the following local packages: detect-targets

## [0.15.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.15.0...binstalk-manifests-v0.15.1) - 2024-08-25

### Other
- updated the following local packages: detect-targets

## [0.15.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.14.1...binstalk-manifests-v0.15.0) - 2024-08-10

### Other
- updated the following local packages: binstalk-types, detect-targets

## [0.14.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-manifests-v0.14.0...binstalk-manifests-v0.14.1) - 2024-08-04

### Other
- updated the following local packages: detect-targets, fs-lock
