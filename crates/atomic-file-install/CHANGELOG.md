# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.0.1](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v2.0.0...atomic-file-install-v2.0.1) - 2026-12-26

### Other

- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))

## [2.0.0](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.17...atomic-file-install-v2.0.0) - 2026-12-20

### Added

- Install bins of one file in the package as symlinks or hard links ([#2930](https://github.com/cargo-bins/cargo-binstall/pull/2930))

### Fixed

- *(atomic-file-install)* Install over a running exe on Windows without leftovers ([#2938](https://github.com/cargo-bins/cargo-binstall/pull/2938))

### Other

- Extract each file to a NamedTempFile, held open until installed ([#2934](https://github.com/cargo-bins/cargo-binstall/pull/2934))

## [1.0.17](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.16...atomic-file-install-v1.0.17) - 2026-12-12

### Other

- *(deps)* bump the deps group with 3 updates ([#2925](https://github.com/cargo-bins/cargo-binstall/pull/2925))

## [1.0.16](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.15...atomic-file-install-v1.0.16) - 2026-11-28

### Other

- Share repository lookups and downloads between crates installed together ([#2839](https://github.com/cargo-bins/cargo-binstall/pull/2839))

## [1.0.15](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.14...atomic-file-install-v1.0.15) - 2026-11-21

### Fixed

- *(atomic-file-install)* copy instead of moving the target in the Windows symlink fallback ([#2746](https://github.com/cargo-bins/cargo-binstall/pull/2746))

### Other

- use windows-sys instead of windows ([#2764](https://github.com/cargo-bins/cargo-binstall/pull/2764))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))

## [1.0.14](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.13...atomic-file-install-v1.0.14) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [1.0.13](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.12...atomic-file-install-v1.0.13) - 2025-11-05

### Other

- Update documentation link in Cargo.toml ([#2355](https://github.com/cargo-bins/cargo-binstall/pull/2355))

## [1.0.12](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.11...atomic-file-install-v1.0.12) - 2025-09-06

### Other

- *(deps)* bump the deps group with 2 updates ([#2298](https://github.com/cargo-bins/cargo-binstall/pull/2298))

## [1.0.11](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.10...atomic-file-install-v1.0.11) - 2025-03-19

### Other

- *(deps)* bump windows from 0.60.0 to 0.61.1 in the deps group across 1 directory ([#2097](https://github.com/cargo-bins/cargo-binstall/pull/2097))

## [1.0.10](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.9...atomic-file-install-v1.0.10) - 2025-02-22

### Other

- *(deps)* bump windows from 0.59.0 to 0.60.0 in the deps group across 1 directory (#2063)

## [1.0.9](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.8...atomic-file-install-v1.0.9) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [1.0.8](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.7...atomic-file-install-v1.0.8) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [1.0.7](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.6...atomic-file-install-v1.0.7) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [1.0.6](https://github.com/cargo-bins/cargo-binstall/compare/atomic-file-install-v1.0.5...atomic-file-install-v1.0.6) - 2024-11-18

### Other

- Upgrade transitive dependencies ([#1969](https://github.com/cargo-bins/cargo-binstall/pull/1969))
