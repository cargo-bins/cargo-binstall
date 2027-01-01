# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.7.0...binstalk-git-repo-api-v0.8.0) - 2027-01-01

### Added

- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))

### Fixed

- [**breaking**] verify GitHub attestations that are only at their `bundle_url` ([#3116](https://github.com/cargo-bins/cargo-binstall/pull/3116))
- *(git-repo-api)* ask a mirror of GitHub without a token ([#3087](https://github.com/cargo-bins/cargo-binstall/pull/3087))
- *(git-repo-api)* recognise the rate limit of GitHub's GraphQL API ([#3082](https://github.com/cargo-bins/cargo-binstall/pull/3082))
- redact urls in the logs and errors of pkg-url, repository and registry ([#3045](https://github.com/cargo-bins/cargo-binstall/pull/3045))
- *(binstalk-fetchers)* ask the GitHub API about a release once, even if it fails ([#3049](https://github.com/cargo-bins/cargo-binstall/pull/3049))
- *(binstalk-fetchers)* wait up to 2 minutes for the API to look up attestations ([#3043](https://github.com/cargo-bins/cargo-binstall/pull/3043))

### Other

- *(downloader)* [**breaking**] one `ClientBuilder` to make a `Client` ([#3135](https://github.com/cargo-bins/cargo-binstall/pull/3135))
- [**breaking**] put the clients and the signature policy in `FetchContext` ([#3134](https://github.com/cargo-bins/cargo-binstall/pull/3134))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- *(fetchers)* [**breaking**] check the asset lists of all websites in one place ([#3098](https://github.com/cargo-bins/cargo-binstall/pull/3098))
- *(fetchers)* [**breaking**] share one fetcher per strategy between all crates ([#3092](https://github.com/cargo-bins/cargo-binstall/pull/3092))
- *(git-repo-api)* [**breaking**] `GhRemote`, a `Remote` with the rules of GitHub ([#3081](https://github.com/cargo-bins/cargo-binstall/pull/3081))
- *(git-repo-api)* [**breaking**] ask through `dyn Remote` ([#3077](https://github.com/cargo-bins/cargo-binstall/pull/3077))
- move sync prefixes out of async state machines ([#3053](https://github.com/cargo-bins/cargo-binstall/pull/3053))

## [0.7.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.6.1...binstalk-git-repo-api-v0.7.0) - 2026-12-20

### Other

- return futures directly from async fns that wrap one await ([#2964](https://github.com/cargo-bins/cargo-binstall/pull/2964))
- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))

## [0.6.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.6.0...binstalk-git-repo-api-v0.6.1) - 2026-12-12

### Added

- verify GitHub artifact attestations of release assets ([#2826](https://github.com/cargo-bins/cargo-binstall/pull/2826))
- `--mirror FROM=TO` to send requests for a url prefix to a mirror ([#2894](https://github.com/cargo-bins/cargo-binstall/pull/2894))

### Other

- List release assets on GitLab, Codeberg, Bitbucket and SourceForge ([#2824](https://github.com/cargo-bins/cargo-binstall/pull/2824))

## [0.6.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.54...binstalk-git-repo-api-v0.6.0) - 2026-11-28

### Fixed

- keep tokens out of logs, error messages and --help ([#2872](https://github.com/cargo-bins/cargo-binstall/pull/2872))

### Other

- do not keep the GitHub API request future twice ([#2870](https://github.com/cargo-bins/cargo-binstall/pull/2870))
- fewer repository requests for crates sharing a repository ([#2860](https://github.com/cargo-bins/cargo-binstall/pull/2860))
- *(binstalk-fetchers)* check each candidate in its own repository ([#2856](https://github.com/cargo-bins/cargo-binstall/pull/2856))
- Cache per crate in the fetchers, not in binstalk-git-repo-api ([#2813](https://github.com/cargo-bins/cargo-binstall/pull/2813))
- Look up release tags with git ls-refs and GitHub assets without the API ([#2808](https://github.com/cargo-bins/cargo-binstall/pull/2808))
- fetch the assets of all candidate releases in one GraphQL query ([#2807](https://github.com/cargo-bins/cargo-binstall/pull/2807))
- skip release tags that don't exist by HEAD-ing their page on github.com ([#2806](https://github.com/cargo-bins/cargo-binstall/pull/2806))

## [0.5.54](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.53...binstalk-git-repo-api-v0.5.54) - 2026-11-21

### Fixed

- stop waiting on GitHub API rate limits ([#2798](https://github.com/cargo-bins/cargo-binstall/pull/2798))

### Other

- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))
- Adopt std APIs available at current MSRVs and deny warnings in CI ([#2755](https://github.com/cargo-bins/cargo-binstall/pull/2755))

## [0.5.53](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.52...binstalk-git-repo-api-v0.5.53) - 2026-10-31

### Other

- updated the following local packages: binstalk-downloader

## [0.5.52](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.51...binstalk-git-repo-api-v0.5.52) - 2026-10-17

### Added

- add --dns to select the DNS resolver at runtime ([#2709](https://github.com/cargo-bins/cargo-binstall/pull/2709))

## [0.5.51](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.50...binstalk-git-repo-api-v0.5.51) - 2026-10-10

### Fixed

- *(git-repo-api)* trim the GitHub token and ignore an invalid one ([#2706](https://github.com/cargo-bins/cargo-binstall/pull/2706))

## [0.5.50](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.49...binstalk-git-repo-api-v0.5.50) - 2026-10-02

### Other

- updated the following local packages: binstalk-downloader

## [0.5.49](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.48...binstalk-git-repo-api-v0.5.49) - 2026-09-26

### Other

- updated the following local packages: binstalk-downloader

## [0.5.48](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.47...binstalk-git-repo-api-v0.5.48) - 2026-09-05

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.47](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.46...binstalk-git-repo-api-v0.5.47) - 2026-08-22

### Added

- add --allow-insecure-http to permit plaintext HTTP ([#2635](https://github.com/cargo-bins/cargo-binstall/pull/2635))

## [0.5.46](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.45...binstalk-git-repo-api-v0.5.46) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.5.45](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.44...binstalk-git-repo-api-v0.5.45) - 2026-07-11

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.44](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.43...binstalk-git-repo-api-v0.5.44) - 2026-06-20

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.43](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.42...binstalk-git-repo-api-v0.5.43) - 2026-06-06

### Other

- *(deps)* bump the deps group with 2 updates ([#2566](https://github.com/cargo-bins/cargo-binstall/pull/2566))

## [0.5.42](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.41...binstalk-git-repo-api-v0.5.42) - 2026-05-06

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.41](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.40...binstalk-git-repo-api-v0.5.41) - 2026-05-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.40](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.39...binstalk-git-repo-api-v0.5.40) - 2026-04-10

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.5.39](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.38...binstalk-git-repo-api-v0.5.39) - 2026-03-21

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.38](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.37...binstalk-git-repo-api-v0.5.38) - 2026-02-28

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.37](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.36...binstalk-git-repo-api-v0.5.37) - 2026-02-13

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.36](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.35...binstalk-git-repo-api-v0.5.36) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.5.35](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.34...binstalk-git-repo-api-v0.5.35) - 2026-01-23

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.34](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.33...binstalk-git-repo-api-v0.5.34) - 2026-01-18

### Other

- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))

## [0.5.33](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.32...binstalk-git-repo-api-v0.5.33) - 2025-12-27

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.32](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.31...binstalk-git-repo-api-v0.5.32) - 2025-12-20

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.31](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.30...binstalk-git-repo-api-v0.5.31) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [0.5.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.29...binstalk-git-repo-api-v0.5.30) - 2025-11-23

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.28...binstalk-git-repo-api-v0.5.29) - 2025-11-15

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.27...binstalk-git-repo-api-v0.5.28) - 2025-11-09

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.26...binstalk-git-repo-api-v0.5.27) - 2025-10-25

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.25...binstalk-git-repo-api-v0.5.26) - 2025-10-24

### Other

- *(lints)* introduce typos-cli config in `Cargo.toml` and handle typos ([#2337](https://github.com/cargo-bins/cargo-binstall/pull/2337))

## [0.5.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.24...binstalk-git-repo-api-v0.5.25) - 2025-09-14

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.23...binstalk-git-repo-api-v0.5.24) - 2025-08-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.22...binstalk-git-repo-api-v0.5.23) - 2025-07-25

### Other

- Disable unnecessary testing breaking ci ([#2228](https://github.com/cargo-bins/cargo-binstall/pull/2228))
- *(deps)* bump tokio from 1.46.0 to 1.46.1 in the deps group ([#2222](https://github.com/cargo-bins/cargo-binstall/pull/2222))

## [0.5.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.21...binstalk-git-repo-api-v0.5.22) - 2025-06-06

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.20...binstalk-git-repo-api-v0.5.21) - 2025-05-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.19...binstalk-git-repo-api-v0.5.20) - 2025-05-16

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.18...binstalk-git-repo-api-v0.5.19) - 2025-04-05

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.17...binstalk-git-repo-api-v0.5.18) - 2025-03-19

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.16...binstalk-git-repo-api-v0.5.17) - 2025-03-15

### Other

- *(deps)* bump tokio from 1.43.0 to 1.44.0 in the deps group ([#2079](https://github.com/cargo-bins/cargo-binstall/pull/2079))

## [0.5.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.15...binstalk-git-repo-api-v0.5.16) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.5.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.14...binstalk-git-repo-api-v0.5.15) - 2025-02-28

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.13...binstalk-git-repo-api-v0.5.14) - 2025-02-11

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.12...binstalk-git-repo-api-v0.5.13) - 2025-02-04

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.11...binstalk-git-repo-api-v0.5.12) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.5.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.10...binstalk-git-repo-api-v0.5.11) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.5.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.9...binstalk-git-repo-api-v0.5.10) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.5.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.8...binstalk-git-repo-api-v0.5.9) - 2025-01-04

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.7...binstalk-git-repo-api-v0.5.8) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.5.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.6...binstalk-git-repo-api-v0.5.7) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.5.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.5...binstalk-git-repo-api-v0.5.6) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.5.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.4...binstalk-git-repo-api-v0.5.5) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.5.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.3...binstalk-git-repo-api-v0.5.4) - 2024-11-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.2...binstalk-git-repo-api-v0.5.3) - 2024-10-12

### Fixed

- *(gh_api_client)* remote client should never being shared everywhere because the underlying connection pool will be reused. ([#1930](https://github.com/cargo-bins/cargo-binstall/pull/1930))

### Other

- Fix binstalk-git-repo-api on PR of forks ([#1932](https://github.com/cargo-bins/cargo-binstall/pull/1932))

## [0.5.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.1...binstalk-git-repo-api-v0.5.2) - 2024-09-11

### Other

- report to new stats server (with status) ([#1912](https://github.com/cargo-bins/cargo-binstall/pull/1912))

## [0.5.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.5.0...binstalk-git-repo-api-v0.5.1) - 2024-08-12

### Other
- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.5.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-git-repo-api-v0.4.0...binstalk-git-repo-api-v0.5.0) - 2024-08-10

### Other
- updated the following local packages: binstalk-downloader, binstalk-downloader
