# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.18.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.17.0...binstalk-downloader-v0.18.0) - 2027-01-01

### Added

- *(downloader)* continue downloads that were asked for with headers ([#3083](https://github.com/cargo-bins/cargo-binstall/pull/3083))
- [**breaking**] `Remote` and `Download` traits, implemented by `Client` ([#3075](https://github.com/cargo-bins/cargo-binstall/pull/3075))
- [**breaking**] add the `Fs` trait, and use it to lock the manifests ([#3055](https://github.com/cargo-bins/cargo-binstall/pull/3055))
- *(bin)* send git's requests with the same HTTP client ([#3018](https://github.com/cargo-bins/cargo-binstall/pull/3018))
- *(bin)* honour more of Cargo's http and net config ([#3013](https://github.com/cargo-bins/cargo-binstall/pull/3013))
- *(downloader)* read tar with tar-framing, expand pax 1.0 sparse files ([#2999](https://github.com/cargo-bins/cargo-binstall/pull/2999))
- *(downloader)* cancel dropped Windows lookups, run resolver tests on Windows CI ([#3004](https://github.com/cargo-bins/cargo-binstall/pull/3004))

### Fixed

- [**breaking**] warn if a failing server can't tell whether a package exists ([#3115](https://github.com/cargo-bins/cargo-binstall/pull/3115))
- *(downloader)* don't ask again for what isn't there after a rate limit ([#3114](https://github.com/cargo-bins/cargo-binstall/pull/3114))
- *(downloader)* keep the query of a git url out of the logs ([#3113](https://github.com/cargo-bins/cargo-binstall/pull/3113))
- *(downloader)* don't resume when the server serves no ranges ([#2993](https://github.com/cargo-bins/cargo-binstall/pull/2993))
- *(downloader)* refuse zips that name an entry otherwise in places ([#3034](https://github.com/cargo-bins/cargo-binstall/pull/3034))
- *(downloader)* keep credentials and queries out of logs and errors ([#2991](https://github.com/cargo-bins/cargo-binstall/pull/2991))
- *(downloader)* don't panic on Ctrl-C while extracting ([#3066](https://github.com/cargo-bins/cargo-binstall/pull/3066))
- *(binstalk-downloader)* wait longer when retrying more than twice ([#3052](https://github.com/cargo-bins/cargo-binstall/pull/3052))
- clearer errors, logs and --help ([#3050](https://github.com/cargo-bins/cargo-binstall/pull/3050))
- *(binstalk-fetchers)* ask the GitHub API about a release once, even if it fails ([#3049](https://github.com/cargo-bins/cargo-binstall/pull/3049))
- *(binstalk-fetchers)* wait up to 2 minutes for the API to look up attestations ([#3043](https://github.com/cargo-bins/cargo-binstall/pull/3043))
- *(binstalk-fetchers)* [**breaking**] update Sigstore's trusted roots through `Client` ([#3017](https://github.com/cargo-bins/cargo-binstall/pull/3017))
- *(downloader)* keep the secrets of a redirect out of errors ([#3033](https://github.com/cargo-bins/cargo-binstall/pull/3033))

### Other

- [**breaking**] pick the exit code of a failed registry in the binary, 69 for HTTP ([#3145](https://github.com/cargo-bins/cargo-binstall/pull/3145))
- [**breaking**] make `FoundCrate` a struct instead of a trait ([#3143](https://github.com/cargo-bins/cargo-binstall/pull/3143))
- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- *(downloader)* [**breaking**] one `ClientBuilder` to make a `Client` ([#3135](https://github.com/cargo-bins/cargo-binstall/pull/3135))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- move reading root certificates to binstalk-downloader ([#3118](https://github.com/cargo-bins/cargo-binstall/pull/3118))
- pin the requests of a whole install from GitHub ([#3122](https://github.com/cargo-bins/cargo-binstall/pull/3122))
- no credentials in the logs or errors of a whole install ([#3120](https://github.com/cargo-bins/cargo-binstall/pull/3120))
- *(downloader)* check the tar and zip readers against the tar and zip crates ([#3035](https://github.com/cargo-bins/cargo-binstall/pull/3035))
- *(downloader)* check tar extraction against a simple model on random archives ([#2992](https://github.com/cargo-bins/cargo-binstall/pull/2992))
- don't reopen extracted files to only read them ([#3091](https://github.com/cargo-bins/cargo-binstall/pull/3091))
- answer the network tests from memory with `FakeRemote` ([#3088](https://github.com/cargo-bins/cargo-binstall/pull/3088))
- *(downloader)* simplify collect_bytes ([#3084](https://github.com/cargo-bins/cargo-binstall/pull/3084))
- *(downloader)* [**breaking**] remove what the traits replaced ([#3080](https://github.com/cargo-bins/cargo-binstall/pull/3080))
- *(git-repo-api)* [**breaking**] ask through `dyn Remote` ([#3077](https://github.com/cargo-bins/cargo-binstall/pull/3077))
- [**breaking**] git through `Remote::git` ([#3076](https://github.com/cargo-bins/cargo-binstall/pull/3076))
- [**breaking**] write the settings file with a `WriteDir` ([#3065](https://github.com/cargo-bins/cargo-binstall/pull/3065))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))
- Use simple-git only in binstalk-downloader ([#3037](https://github.com/cargo-bins/cargo-binstall/pull/3037))
- Report a failed git request like any other ([#3029](https://github.com/cargo-bins/cargo-binstall/pull/3029))
- move sync prefixes out of async state machines ([#3053](https://github.com/cargo-bins/cargo-binstall/pull/3053))
- async extraction with block_in_place writes, bins found by fetchers ([#2995](https://github.com/cargo-bins/cargo-binstall/pull/2995))

## [0.17.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.16.0...binstalk-downloader-v0.17.0) - 2026-12-20

### Added

- *(downloader)* resolve with async GetAddrInfoExW on Windows ([#3001](https://github.com/cargo-bins/cargo-binstall/pull/3001))
- *(downloader)* re-enable DNSSEC validation in lax mode, skip it where the DNS server serves none (WSL) ([#2951](https://github.com/cargo-bins/cargo-binstall/pull/2951))
- *(openpgp)* check expiry against the package's upload time ([#2940](https://github.com/cargo-bins/cargo-binstall/pull/2940))
- Install bins of one file in the package as symlinks or hard links ([#2930](https://github.com/cargo-bins/cargo-binstall/pull/2930))
- *(binstalk-downloader)* Extract tar hard links ([#2931](https://github.com/cargo-bins/cargo-binstall/pull/2931))

### Fixed

- *(downloader)* actually use DoT via opportunistic encryption ([#2998](https://github.com/cargo-bins/cargo-binstall/pull/2998))
- *(bin)* load every certificate of a root certificate bundle ([#2997](https://github.com/cargo-bins/cargo-binstall/pull/2997))

### Other

- switch zip extraction to Astral's async_zip fork ([#2730](https://github.com/cargo-bins/cargo-binstall/pull/2730))
- shrink the release binary by ~263 KiB ([#2994](https://github.com/cargo-bins/cargo-binstall/pull/2994))
- return futures directly from async fns that wrap one await ([#2964](https://github.com/cargo-bins/cargo-binstall/pull/2964))
- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- [**breaking**] DataVerifier only takes the data in; signatures verify in one extract_verified() ([#2944](https://github.com/cargo-bins/cargo-binstall/pull/2944))
- Extract each file to a NamedTempFile, held open until installed ([#2934](https://github.com/cargo-bins/cargo-binstall/pull/2934))

## [0.16.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.15.0...binstalk-downloader-v0.16.0) - 2026-12-12

### Added

- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))
- `--mirror FROM=TO` to send requests for a url prefix to a mirror ([#2894](https://github.com/cargo-bins/cargo-binstall/pull/2894))
- keep the client-side rate limit per host ([#2838](https://github.com/cargo-bins/cargo-binstall/pull/2838))

### Fixed

- keep mirror credentials out of errors ([#2906](https://github.com/cargo-bins/cargo-binstall/pull/2906))
- reject non-success statuses reqwest lets through, e.g. 618 ([#2897](https://github.com/cargo-bins/cargo-binstall/pull/2897))

### Other

- Store extracted files flat, keep the tree in ExtractedFiles ([#2921](https://github.com/cargo-bins/cargo-binstall/pull/2921))
- *(binstalk-downloader)* extract through an ExtractFs trait ([#2909](https://github.com/cargo-bins/cargo-binstall/pull/2909))
- move Settings into binstalk-manifests ([#2905](https://github.com/cargo-bins/cargo-binstall/pull/2905))
- build the registry token header once, not per request ([#2904](https://github.com/cargo-bins/cargo-binstall/pull/2904))
- *(deps)* bump netdev from 0.47.0 to 0.48.0 in the deps group ([#2901](https://github.com/cargo-bins/cargo-binstall/pull/2901))

## [0.15.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.14.2...binstalk-downloader-v0.15.0) - 2026-11-28

### Added

- suggest `--dns system` when hickory-dns fails to resolve a host ([#2858](https://github.com/cargo-bins/cargo-binstall/pull/2858))
- use Cargo's http.proxy setting ([#2852](https://github.com/cargo-bins/cargo-binstall/pull/2852))

### Fixed

- keep tokens out of logs, error messages and --help ([#2872](https://github.com/cargo-bins/cargo-binstall/pull/2872))

### Other

- skip a hidden github.com repository's candidates without a token ([#2876](https://github.com/cargo-bins/cargo-binstall/pull/2876))
- keep an HTTP request once in the future that sends it ([#2869](https://github.com/cargo-bins/cargo-binstall/pull/2869))
- don't GET a github.com repository page again after its HEAD fails ([#2865](https://github.com/cargo-bins/cargo-binstall/pull/2865))
- Download the package from the GET that found it ([#2818](https://github.com/cargo-bins/cargo-binstall/pull/2818))
- Queue rate-limited requests instead of waking them all each window ([#2816](https://github.com/cargo-bins/cargo-binstall/pull/2816))
- Look up release tags with git ls-refs and GitHub assets without the API ([#2808](https://github.com/cargo-bins/cargo-binstall/pull/2808))

## [0.14.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.14.1...binstalk-downloader-v0.14.2) - 2026-11-21

### Added

- Support single binaries compressed without a tar (gz/bz2/xz/zst) ([#2785](https://github.com/cargo-bins/cargo-binstall/pull/2785))
- *(binstalk-downloader)* continue downloads whose body stops early ([#2641](https://github.com/cargo-bins/cargo-binstall/pull/2641))

### Fixed

- stop waiting on GitHub API rate limits ([#2798](https://github.com/cargo-bins/cargo-binstall/pull/2798))
- Retry 500 and 502 responses like other transient server errors ([#2796](https://github.com/cargo-bins/cargo-binstall/pull/2796))

### Other

- use aws-lc-rs for hickory-resolver instead of ring ([#2777](https://github.com/cargo-bins/cargo-binstall/pull/2777))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))
- Adopt std APIs available at current MSRVs and deny warnings in CI ([#2755](https://github.com/cargo-bins/cargo-binstall/pull/2755))

## [0.14.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.14.0...binstalk-downloader-v0.14.1) - 2026-10-31

### Other

- *(deps)* bump netdev from 0.46.3 to 0.47.0 in the deps group ([#2728](https://github.com/cargo-bins/cargo-binstall/pull/2728))

## [0.14.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.48...binstalk-downloader-v0.14.0) - 2026-10-17

### Added

- add --dns to select the DNS resolver at runtime ([#2709](https://github.com/cargo-bins/cargo-binstall/pull/2709))

## [0.13.48](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.47...binstalk-downloader-v0.13.48) - 2026-10-02

### Other

- Fix zip extraction to prevent absolute path ([#2685](https://github.com/cargo-bins/cargo-binstall/pull/2685))

## [0.13.47](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.46...binstalk-downloader-v0.13.47) - 2026-09-26

### Other

- *(deps)* bump the deps group with 2 updates ([#2662](https://github.com/cargo-bins/cargo-binstall/pull/2662))

## [0.13.46](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.45...binstalk-downloader-v0.13.46) - 2026-09-05

### Other

- *(deps)* bump astral-tokio-tar from 0.6.4 to 0.7.0 in the deps group ([#2654](https://github.com/cargo-bins/cargo-binstall/pull/2654))

## [0.13.45](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.44...binstalk-downloader-v0.13.45) - 2026-08-22

### Added

- add --allow-insecure-http to permit plaintext HTTP ([#2635](https://github.com/cargo-bins/cargo-binstall/pull/2635))

### Other

- *(deps)* bump netdev from 0.45.0 to 0.46.0 in the deps group ([#2632](https://github.com/cargo-bins/cargo-binstall/pull/2632))

## [0.13.44](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.43...binstalk-downloader-v0.13.44) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.13.43](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.42...binstalk-downloader-v0.13.43) - 2026-07-11

### Other

- Prefer ipv6 ([#2595](https://github.com/cargo-bins/cargo-binstall/pull/2595))

## [0.13.42](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.41...binstalk-downloader-v0.13.42) - 2026-06-20

### Other

- *(deps)* bump the deps group with 2 updates ([#2589](https://github.com/cargo-bins/cargo-binstall/pull/2589))

## [0.13.41](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.40...binstalk-downloader-v0.13.41) - 2026-06-06

### Other

- *(deps)* bump netdev from 0.43.0 to 0.44.0 in the deps group ([#2581](https://github.com/cargo-bins/cargo-binstall/pull/2581))
- IPv6 DNS issue ([#2579](https://github.com/cargo-bins/cargo-binstall/pull/2579))
- Remove quad9 dns fallback ([#2572](https://github.com/cargo-bins/cargo-binstall/pull/2572))
- *(deps)* bump the deps group with 2 updates ([#2566](https://github.com/cargo-bins/cargo-binstall/pull/2566))

## [0.13.40](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.39...binstalk-downloader-v0.13.40) - 2026-05-06

### Other

- Disable dnssec and set dns timeout to 750ms ([#2560](https://github.com/cargo-bins/cargo-binstall/pull/2560))

## [0.13.39](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.38...binstalk-downloader-v0.13.39) - 2026-05-02

### Fixed

- fallback to hickory_resolver's default config if reading /etc/resolv.conf fails ([#2550](https://github.com/cargo-bins/cargo-binstall/pull/2550))

### Other

- *(deps)* bump hickory-resolver from 0.26.0 to 0.26.1 in the deps group ([#2555](https://github.com/cargo-bins/cargo-binstall/pull/2555))
- *(deps)* bump the deps group with 4 updates ([#2544](https://github.com/cargo-bins/cargo-binstall/pull/2544))
- Fix clippy in async_extractor ([#2538](https://github.com/cargo-bins/cargo-binstall/pull/2538))

## [0.13.38](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.37...binstalk-downloader-v0.13.38) - 2026-04-10

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.13.37](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.36...binstalk-downloader-v0.13.37) - 2026-03-21

### Other

- *(deps)* bump netdev from 0.40.1 to 0.41.0 in the deps group ([#2509](https://github.com/cargo-bins/cargo-binstall/pull/2509))
- *(deps)* bump astral-tokio-tar from 0.5.6 to 0.6.0 ([#2504](https://github.com/cargo-bins/cargo-binstall/pull/2504))

## [0.13.36](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.35...binstalk-downloader-v0.13.36) - 2026-02-28

### Other

- Correctly parse `x-ratelimit-reset` as epoch timestamp or delta-seconds ([#2485](https://github.com/cargo-bins/cargo-binstall/pull/2485))

## [0.13.35](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.34...binstalk-downloader-v0.13.35) - 2026-02-13

### Other

- *(deps)* bump bytes from 1.11.0 to 1.11.1 ([#2478](https://github.com/cargo-bins/cargo-binstall/pull/2478))
- Enable features system-proxy and charset of reqwest by default ([#2474](https://github.com/cargo-bins/cargo-binstall/pull/2474))

## [0.13.34](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.33...binstalk-downloader-v0.13.34) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.13.33](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.32...binstalk-downloader-v0.13.33) - 2026-01-23

### Other

- updated the following local packages: binstalk-types

## [0.13.32](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.31...binstalk-downloader-v0.13.32) - 2026-01-18

### Other

- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))
- Upgrade reqwest to version 0.13.1 ([#2416](https://github.com/cargo-bins/cargo-binstall/pull/2416))

## [0.13.31](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.30...binstalk-downloader-v0.13.31) - 2025-12-27

### Other

- *(deps)* bump netdev from 0.39.0 to 0.40.0 in the deps group ([#2410](https://github.com/cargo-bins/cargo-binstall/pull/2410))

## [0.13.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.29...binstalk-downloader-v0.13.30) - 2025-12-20

### Other

- Replace doc_auto_cfg with doc_cfg ([#2402](https://github.com/cargo-bins/cargo-binstall/pull/2402))

## [0.13.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.28...binstalk-downloader-v0.13.29) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [0.13.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.27...binstalk-downloader-v0.13.28) - 2025-11-23

### Other

- Use netdev instead of default-net/ipconfig on Windows ([#2378](https://github.com/cargo-bins/cargo-binstall/pull/2378))

## [0.13.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.26...binstalk-downloader-v0.13.27) - 2025-11-15

### Other

- *(deps)* bump bytes from 1.10.1 to 1.11.0 in the deps group ([#2371](https://github.com/cargo-bins/cargo-binstall/pull/2371))

## [0.13.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.25...binstalk-downloader-v0.13.26) - 2025-11-09

### Other

- Update rc-zip-sync version to 4.3.5 ([#2362](https://github.com/cargo-bins/cargo-binstall/pull/2362))

## [0.13.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.24...binstalk-downloader-v0.13.25) - 2025-10-25

### Fixed

- fix CVE-2025-62518 ([#2340](https://github.com/cargo-bins/cargo-binstall/pull/2340))

### Other

- *(deps)* bump flate2 from 1.1.4 to 1.1.5 in the deps group ([#2342](https://github.com/cargo-bins/cargo-binstall/pull/2342))

## [0.13.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.23...binstalk-downloader-v0.13.24) - 2025-10-24

### Other

- *(lints)* introduce typos-cli config in `Cargo.toml` and handle typos ([#2337](https://github.com/cargo-bins/cargo-binstall/pull/2337))
- *(deps)* bump rc-zip-sync from 4.3.1 to 4.3.2 in the deps group ([#2334](https://github.com/cargo-bins/cargo-binstall/pull/2334))

## [0.13.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.22...binstalk-downloader-v0.13.23) - 2025-09-14

### Added

- respect socks5 in `https_proxy` ([#2306](https://github.com/cargo-bins/cargo-binstall/pull/2306))

## [0.13.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.21...binstalk-downloader-v0.13.22) - 2025-08-30

### Other

- Upgrade compression libraries ([#2289](https://github.com/cargo-bins/cargo-binstall/pull/2289))

## [0.13.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.20...binstalk-downloader-v0.13.21) - 2025-07-25

### Other

- *(deps)* bump tokio from 1.46.0 to 1.46.1 in the deps group ([#2222](https://github.com/cargo-bins/cargo-binstall/pull/2222))

## [0.13.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.19...binstalk-downloader-v0.13.20) - 2025-06-06

### Other

- updated the following local packages: binstalk-types

## [0.13.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.18...binstalk-downloader-v0.13.19) - 2025-05-30

### Other

- Upgrade reqwest to 0.12.17 ([#2168](https://github.com/cargo-bins/cargo-binstall/pull/2168))

## [0.13.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.17...binstalk-downloader-v0.13.18) - 2025-05-16

### Other

- Upgrade transitive dependencies ([#2154](https://github.com/cargo-bins/cargo-binstall/pull/2154))

## [0.13.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.16...binstalk-downloader-v0.13.17) - 2025-04-05

### Other

- Fix clippy lints ([#2111](https://github.com/cargo-bins/cargo-binstall/pull/2111))

## [0.13.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.15...binstalk-downloader-v0.13.16) - 2025-03-19

### Other

- Fix clippy warnings for detect-targets and binstalk-downloader ([#2098](https://github.com/cargo-bins/cargo-binstall/pull/2098))
- Bump hickory-resolver to 0.25.1 ([#2096](https://github.com/cargo-bins/cargo-binstall/pull/2096))

## [0.13.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.14...binstalk-downloader-v0.13.15) - 2025-03-15

### Other

- *(deps)* bump the deps group with 2 updates ([#2084](https://github.com/cargo-bins/cargo-binstall/pull/2084))
- *(deps)* bump tokio from 1.43.0 to 1.44.0 in the deps group ([#2079](https://github.com/cargo-bins/cargo-binstall/pull/2079))

## [0.13.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.13...binstalk-downloader-v0.13.14) - 2025-03-07

### Other

- Use bzip2/libbz2-rs-sys ([#2071](https://github.com/cargo-bins/cargo-binstall/pull/2071))
- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.13.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.12...binstalk-downloader-v0.13.13) - 2025-02-28

### Other

- Use flate2/zlib-rs for dev/release build ([#2068](https://github.com/cargo-bins/cargo-binstall/pull/2068))

## [0.13.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.11...binstalk-downloader-v0.13.12) - 2025-02-11

### Other

- Upgrade hickory-resolver to 0.25.0-alpha.5 ([#2038](https://github.com/cargo-bins/cargo-binstall/pull/2038))

## [0.13.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.10...binstalk-downloader-v0.13.11) - 2025-02-04

### Added

- *(downloader)* allow remote::Client to be customised (#2035)

## [0.13.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.9...binstalk-downloader-v0.13.10) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.13.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.8...binstalk-downloader-v0.13.9) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.13.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.7...binstalk-downloader-v0.13.8) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.13.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.6...binstalk-downloader-v0.13.7) - 2025-01-04

### Other

- *(deps)* bump the deps group with 2 updates (#2010)

## [0.13.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.5...binstalk-downloader-v0.13.6) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.13.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.4...binstalk-downloader-v0.13.5) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.13.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.3...binstalk-downloader-v0.13.4) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.13.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.2...binstalk-downloader-v0.13.3) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.13.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.1...binstalk-downloader-v0.13.2) - 2024-11-02

### Other

- Use rc-zip-sync for zip extraction ([#1942](https://github.com/cargo-bins/cargo-binstall/pull/1942))

## [0.13.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.13.0...binstalk-downloader-v0.13.1) - 2024-08-12

### Other
- Enable happy eyeballs when using hickory-dns ([#1877](https://github.com/cargo-bins/cargo-binstall/pull/1877))

## [0.13.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-downloader-v0.12.0...binstalk-downloader-v0.13.0) - 2024-08-10

### Other
- Bump hickory-resolver to 0.25.0-alpha.2 ([#1869](https://github.com/cargo-bins/cargo-binstall/pull/1869))
