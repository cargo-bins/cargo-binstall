# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.12.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.11.0...binstalk-bins-v0.12.0) - 2027-01-01

### Added

- [**breaking**] `Remote` and `Download` traits, implemented by `Client` ([#3075](https://github.com/cargo-bins/cargo-binstall/pull/3075))
- [**breaking**] install only to what a `WriteDir` writes to ([#3063](https://github.com/cargo-bins/cargo-binstall/pull/3063))
- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))

### Other

- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- *(fetchers)* [**breaking**] don't depend on binstalk-bins ([#3101](https://github.com/cargo-bins/cargo-binstall/pull/3101))
- *(bins)* [**breaking**] find, check and install all bins at once with `BinFiles` ([#3100](https://github.com/cargo-bins/cargo-binstall/pull/3100))
- [**breaking**] move the `Fetcher` trait to binstalk-types ([#3096](https://github.com/cargo-bins/cargo-binstall/pull/3096))
- *(fetchers)* [**breaking**] a `Bins` trait for the bins found in a package ([#3095](https://github.com/cargo-bins/cargo-binstall/pull/3095))
- don't reopen extracted files to only read them ([#3091](https://github.com/cargo-bins/cargo-binstall/pull/3091))
- *(deps)* bump the deps group across 1 directory with 2 updates ([#3067](https://github.com/cargo-bins/cargo-binstall/pull/3067))
- [**breaking**] write the settings file with a `WriteDir` ([#3065](https://github.com/cargo-bins/cargo-binstall/pull/3065))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))

## [0.11.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.10.0...binstalk-bins-v0.11.0) - 2026-12-20

### Added

- Install bins of one file in the package as symlinks or hard links ([#2930](https://github.com/cargo-bins/cargo-binstall/pull/2930))

### Other

- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- Extract each file to a NamedTempFile, held open until installed ([#2934](https://github.com/cargo-bins/cargo-binstall/pull/2934))

## [0.10.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.9.0...binstalk-bins-v0.10.0) - 2026-12-12

### Added

- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))

### Other

- Store extracted files flat, keep the tree in ExtractedFiles ([#2921](https://github.com/cargo-bins/cargo-binstall/pull/2921))

## [0.9.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.8.0...binstalk-bins-v0.9.0) - 2026-11-28

### Other

- Share repository lookups and downloads between crates installed together ([#2839](https://github.com/cargo-bins/cargo-binstall/pull/2839))
- Use the sole top dir of an archive as bin-dir ([#2829](https://github.com/cargo-bins/cargo-binstall/pull/2829))

## [0.8.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.7.0...binstalk-bins-v0.8.0) - 2026-11-21

### Added

- Support single binaries compressed without a tar (gz/bz2/xz/zst) ([#2785](https://github.com/cargo-bins/cargo-binstall/pull/2785))
- Let `bin-dir` name the dir holding the binaries ([#2783](https://github.com/cargo-bins/cargo-binstall/pull/2783))
- symlink aliases for installed binaries ([#2767](https://github.com/cargo-bins/cargo-binstall/pull/2767))

### Fixed

- *(bins)* reject bin sources resolving outside of the extracted dir ([#2745](https://github.com/cargo-bins/cargo-binstall/pull/2745))

### Other

- Check that generated docs are up to date ([#2759](https://github.com/cargo-bins/cargo-binstall/pull/2759))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))

## [0.7.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.26...binstalk-bins-v0.7.0) - 2026-10-17

### Fixed

- *(bins)* reject bin names that escape the install dir ([#2712](https://github.com/cargo-bins/cargo-binstall/pull/2712))

## [0.6.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.25...binstalk-bins-v0.6.26) - 2026-10-02

### Other

- updated the following local packages: normalize-path

## [0.6.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.24...binstalk-bins-v0.6.25) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.6.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.23...binstalk-bins-v0.6.24) - 2026-04-10

### Other

- updated the following local packages: binstalk-types

## [0.6.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.22...binstalk-bins-v0.6.23) - 2026-02-28

### Other

- updated the following local packages: binstalk-types

## [0.6.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.21...binstalk-bins-v0.6.22) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.6.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.20...binstalk-bins-v0.6.21) - 2026-01-23

### Other

- updated the following local packages: binstalk-types

## [0.6.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.19...binstalk-bins-v0.6.20) - 2026-01-18

### Other

- updated the following local packages: binstalk-types

## [0.6.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.18...binstalk-bins-v0.6.19) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [0.6.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.17...binstalk-bins-v0.6.18) - 2025-11-15

### Other

- updated the following local packages: binstalk-types

## [0.6.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.16...binstalk-bins-v0.6.17) - 2025-11-05

### Other

- updated the following local packages: atomic-file-install

## [0.6.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.15...binstalk-bins-v0.6.16) - 2025-10-24

### Other

- updated the following local packages: binstalk-types

## [0.6.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.14...binstalk-bins-v0.6.15) - 2025-09-06

### Other

- updated the following local packages: atomic-file-install

## [0.6.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.13...binstalk-bins-v0.6.14) - 2025-06-06

### Other

- updated the following local packages: binstalk-types

## [0.6.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.12...binstalk-bins-v0.6.13) - 2025-03-19

### Other

- updated the following local packages: atomic-file-install

## [0.6.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.11...binstalk-bins-v0.6.12) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.6.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.10...binstalk-bins-v0.6.11) - 2025-02-22

### Other

- updated the following local packages: atomic-file-install

## [0.6.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.9...binstalk-bins-v0.6.10) - 2025-02-11

### Other

- updated the following local packages: binstalk-types

## [0.6.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.8...binstalk-bins-v0.6.9) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.6.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.7...binstalk-bins-v0.6.8) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.6.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.6...binstalk-bins-v0.6.7) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.6.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.5...binstalk-bins-v0.6.6) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.6.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.4...binstalk-bins-v0.6.5) - 2024-11-23

### Other

- updated the following local packages: binstalk-types

## [0.6.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.3...binstalk-bins-v0.6.4) - 2024-11-18

### Other

- updated the following local packages: atomic-file-install

## [0.6.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.2...binstalk-bins-v0.6.3) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.6.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.1...binstalk-bins-v0.6.2) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.6.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.6.0...binstalk-bins-v0.6.1) - 2024-11-02

### Other

- Improve UI orompt for installation ([#1950](https://github.com/cargo-bins/cargo-binstall/pull/1950))

## [0.6.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-bins-v0.5.0...binstalk-bins-v0.6.0) - 2024-08-10

### Other
- updated the following local packages: binstalk-types
