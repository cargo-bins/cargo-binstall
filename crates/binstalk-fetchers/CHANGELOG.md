# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.14.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.13.0...binstalk-fetchers-v0.14.0) - 2027-01-01

### Added

- *(fetchers)* [**breaking**] refuse a signature that names another file ([#3131](https://github.com/cargo-bins/cargo-binstall/pull/3131))
- *(fetchers)* require an attestation of QuickInstall packages ([#3130](https://github.com/cargo-bins/cargo-binstall/pull/3130))
- *(fetchers)* refuse QuickInstall packages without a signature ([#3128](https://github.com/cargo-bins/cargo-binstall/pull/3128))
- *(fetchers)* [**breaking**] check the GitHub attestations of QuickInstall's packages ([#3125](https://github.com/cargo-bins/cargo-binstall/pull/3125))
- [**breaking**] `Remote` and `Download` traits, implemented by `Client` ([#3075](https://github.com/cargo-bins/cargo-binstall/pull/3075))

### Fixed

- put a signature's suffix before the package url's query ([#3127](https://github.com/cargo-bins/cargo-binstall/pull/3127))
- [**breaking**] verify GitHub attestations that are only at their `bundle_url` ([#3116](https://github.com/cargo-bins/cargo-binstall/pull/3116))
- [**breaking**] warn if a failing server can't tell whether a package exists ([#3115](https://github.com/cargo-bins/cargo-binstall/pull/3115))
- *(downloader)* don't panic on Ctrl-C while extracting ([#3066](https://github.com/cargo-bins/cargo-binstall/pull/3066))
- redact urls in the logs and errors of pkg-url, repository and registry ([#3045](https://github.com/cargo-bins/cargo-binstall/pull/3045))
- *(binstalk-fetchers)* ask the GitHub API about a release once, even if it fails ([#3049](https://github.com/cargo-bins/cargo-binstall/pull/3049))
- *(binstalk-fetchers)* wait up to 2 minutes for the API to look up attestations ([#3043](https://github.com/cargo-bins/cargo-binstall/pull/3043))
- *(binstalk-fetchers)* [**breaking**] update Sigstore's trusted roots through `Client` ([#3017](https://github.com/cargo-bins/cargo-binstall/pull/3017))

### Other

- share the extraction of both fetchers ([#3149](https://github.com/cargo-bins/cargo-binstall/pull/3149))
- [**breaking**] make `--manifest-path` and `--git` registries too ([#3140](https://github.com/cargo-bins/cargo-binstall/pull/3140))
- *(downloader)* [**breaking**] one `ClientBuilder` to make a `Client` ([#3135](https://github.com/cargo-bins/cargo-binstall/pull/3135))
- [**breaking**] put the clients and the signature policy in `FetchContext` ([#3134](https://github.com/cargo-bins/cargo-binstall/pull/3134))
- [**breaking**] remove public API that nothing uses ([#3132](https://github.com/cargo-bins/cargo-binstall/pull/3132))
- *(fetchers)* [**breaking**] check the asset lists of all websites in one place ([#3098](https://github.com/cargo-bins/cargo-binstall/pull/3098))
- *(fetchers)* decide what verifies a package in one place ([#3097](https://github.com/cargo-bins/cargo-binstall/pull/3097))
- *(types)* [**breaking**] drop `TempPath::persist` and `persist_noclobber` ([#3105](https://github.com/cargo-bins/cargo-binstall/pull/3105))
- *(fetchers)* [**breaking**] don't depend on binstalk-bins ([#3101](https://github.com/cargo-bins/cargo-binstall/pull/3101))
- *(bins)* [**breaking**] find, check and install all bins at once with `BinFiles` ([#3100](https://github.com/cargo-bins/cargo-binstall/pull/3100))
- [**breaking**] move the `Fetcher` trait to binstalk-types ([#3096](https://github.com/cargo-bins/cargo-binstall/pull/3096))
- *(fetchers)* [**breaking**] a `Bins` trait for the bins found in a package ([#3095](https://github.com/cargo-bins/cargo-binstall/pull/3095))
- *(fetchers)* [**breaking**] share one fetcher per strategy between all crates ([#3092](https://github.com/cargo-bins/cargo-binstall/pull/3092))
- answer the network tests from memory with `FakeRemote` ([#3088](https://github.com/cargo-bins/cargo-binstall/pull/3088))
- *(git-repo-api)* [**breaking**] `GhRemote`, a `Remote` with the rules of GitHub ([#3081](https://github.com/cargo-bins/cargo-binstall/pull/3081))
- *(fetchers)* [**breaking**] download through `dyn Remote` ([#3079](https://github.com/cargo-bins/cargo-binstall/pull/3079))
- *(git-repo-api)* [**breaking**] ask through `dyn Remote` ([#3077](https://github.com/cargo-bins/cargo-binstall/pull/3077))
- *(deps)* bump the deps group across 1 directory with 2 updates ([#3067](https://github.com/cargo-bins/cargo-binstall/pull/3067))
- [**breaking**] keep Sigstore's trusted roots with a `WriteDir` ([#3070](https://github.com/cargo-bins/cargo-binstall/pull/3070))
- [**breaking**] extract each package to a `TempDir`, which can only create what is in it ([#3062](https://github.com/cargo-bins/cargo-binstall/pull/3062))
- forbid file system I/O outside of `Fs` with clippy ([#3061](https://github.com/cargo-bins/cargo-binstall/pull/3061))
- move sync prefixes out of async state machines ([#3053](https://github.com/cargo-bins/cargo-binstall/pull/3053))
- async extraction with block_in_place writes, bins found by fetchers ([#2995](https://github.com/cargo-bins/cargo-binstall/pull/2995))

## [0.13.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.12.0...binstalk-fetchers-v0.13.0) - 2026-12-20

### Added

- *(sigstore)* reuse the TUF caches of cosign and gh attestation ([#2943](https://github.com/cargo-bins/cargo-binstall/pull/2943))
- *(openpgp)* check expiry against the package's upload time ([#2940](https://github.com/cargo-bins/cargo-binstall/pull/2940))
- *(signing)* let a signature require GitHub attestations too ([#2929](https://github.com/cargo-bins/cargo-binstall/pull/2929))
- *(sigstore)* keep the trusted roots up to date with TUF ([#2928](https://github.com/cargo-bins/cargo-binstall/pull/2928))
- *(openpgp)* support RFC 9980 post-quantum keys ([#2927](https://github.com/cargo-bins/cargo-binstall/pull/2927))
- *(ssh)* support post-quantum ssh-mldsa44-ed25519 keys ([#2926](https://github.com/cargo-bins/cargo-binstall/pull/2926))
- verify OpenPGP (GnuPG) signatures of packages ([#2827](https://github.com/cargo-bins/cargo-binstall/pull/2827))

### Fixed

- *(openpgp)* read RSA key size without depending on rsa ([#2947](https://github.com/cargo-bins/cargo-binstall/pull/2947))

### Other

- shrink the release binary by ~263 KiB ([#2994](https://github.com/cargo-bins/cargo-binstall/pull/2994))
- *(signing)* verify SSH and OpenPGP signatures with aws-lc, parse with ssh-key and rPGP ([#2961](https://github.com/cargo-bins/cargo-binstall/pull/2961))
- return futures directly from async fns that wrap one await ([#2964](https://github.com/cargo-bins/cargo-binstall/pull/2964))
- switch error handling to exn ([#2744](https://github.com/cargo-bins/cargo-binstall/pull/2744))
- *(openpgp)* compile rPGP's packet parser once ([#2954](https://github.com/cargo-bins/cargo-binstall/pull/2954))
- *(signing)* move Minisign into its own module ([#2948](https://github.com/cargo-bins/cargo-binstall/pull/2948))
- *(signing)* share the SSH/OpenPGP weak-key check and the aws-lc hashing ([#2946](https://github.com/cargo-bins/cargo-binstall/pull/2946))
- [**breaking**] DataVerifier only takes the data in; signatures verify in one extract_verified() ([#2944](https://github.com/cargo-bins/cargo-binstall/pull/2944))
- Extract each file to a NamedTempFile, held open until installed ([#2934](https://github.com/cargo-bins/cargo-binstall/pull/2934))

## [0.12.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.11.0...binstalk-fetchers-v0.12.0) - 2026-12-12

### Added

- verify GitHub artifact attestations of release assets ([#2826](https://github.com/cargo-bins/cargo-binstall/pull/2826))
- verify SSH signatures (sshsig) of packages ([#2822](https://github.com/cargo-bins/cargo-binstall/pull/2822))
- Cap how much a download may write to disk, against decompression bombs ([#2801](https://github.com/cargo-bins/cargo-binstall/pull/2801))
- `--mirror FROM=TO` to send requests for a url prefix to a mirror ([#2894](https://github.com/cargo-bins/cargo-binstall/pull/2894))

### Fixed

- *(release)* keep Ed25519 release keys, verify Minisign 2 signatures ([#2922](https://github.com/cargo-bins/cargo-binstall/pull/2922))

### Other

- Store extracted files flat, keep the tree in ExtractedFiles ([#2921](https://github.com/cargo-bins/cargo-binstall/pull/2921))
- Remove a TempDir only after the ones created inside it ([#2912](https://github.com/cargo-bins/cargo-binstall/pull/2912))
- List release assets on GitLab, Codeberg, Bitbucket and SourceForge ([#2824](https://github.com/cargo-bins/cargo-binstall/pull/2824))

## [0.11.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.54...binstalk-fetchers-v0.11.0) - 2026-11-28

### Added

- look for packages named after the binaries inside GhCrateMeta, before QuickInstall ([#2859](https://github.com/cargo-bins/cargo-binstall/pull/2859))
- Download each binary from its own package when pkg-url has `{ bin }` ([#2784](https://github.com/cargo-bins/cargo-binstall/pull/2784))

### Fixed

- *(binstalk-fetchers)* don't let a queued error drop the resolver's success ([#2854](https://github.com/cargo-bins/cargo-binstall/pull/2854))

### Other

- skip a hidden github.com repository's candidates without a token ([#2876](https://github.com/cargo-bins/cargo-binstall/pull/2876))
- do not keep the GitHub API request future twice ([#2870](https://github.com/cargo-bins/cargo-binstall/pull/2870))
- drop .git from a github.com repository url before looking it up ([#2868](https://github.com/cargo-bins/cargo-binstall/pull/2868))
- don't GET a github.com repository page again after its HEAD fails ([#2865](https://github.com/cargo-bins/cargo-binstall/pull/2865))
- fewer repository requests for crates sharing a repository ([#2860](https://github.com/cargo-bins/cargo-binstall/pull/2860))
- skip the crate's repository lookup when no template uses it ([#2857](https://github.com/cargo-bins/cargo-binstall/pull/2857))
- *(binstalk-fetchers)* check each candidate in its own repository ([#2856](https://github.com/cargo-bins/cargo-binstall/pull/2856))
- *(binstalk-fetchers)* check a release's only candidate with GET ([#2855](https://github.com/cargo-bins/cargo-binstall/pull/2855))
- Share repository lookups and downloads between crates installed together ([#2839](https://github.com/cargo-bins/cargo-binstall/pull/2839))
- Make Fetcher::find return what it found ([#2851](https://github.com/cargo-bins/cargo-binstall/pull/2851))
- Download the package from the GET that found it ([#2818](https://github.com/cargo-bins/cargo-binstall/pull/2818))
- Hint the exact pkg-url, for a crate's own pkg-url too ([#2814](https://github.com/cargo-bins/cargo-binstall/pull/2814))
- Cache per crate in the fetchers, not in binstalk-git-repo-api ([#2813](https://github.com/cargo-bins/cargo-binstall/pull/2813))
- Look up release tags with git ls-refs and GitHub assets without the API ([#2808](https://github.com/cargo-bins/cargo-binstall/pull/2808))
- fetch the assets of all candidate releases in one GraphQL query ([#2807](https://github.com/cargo-bins/cargo-binstall/pull/2807))
- skip release tags that don't exist by HEAD-ing their page on github.com ([#2806](https://github.com/cargo-bins/cargo-binstall/pull/2806))
- check quickinstall with HEAD/GET when there is no GitHub token ([#2805](https://github.com/cargo-bins/cargo-binstall/pull/2805))

## [0.10.54](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.53...binstalk-fetchers-v0.10.54) - 2026-11-21

### Added

- try the pkg-url of the last install first when updating ([#2800](https://github.com/cargo-bins/cargo-binstall/pull/2800))
- Also try arm64/amd64 for { target-arch } in pkg-url ([#2782](https://github.com/cargo-bins/cargo-binstall/pull/2782))
- guess `{name}-v{version}` and `{name}-{version}` GitHub release tags ([#2752](https://github.com/cargo-bins/cargo-binstall/pull/2752))

### Fixed

- stop waiting on GitHub API rate limits ([#2798](https://github.com/cargo-bins/cargo-binstall/pull/2798))
- *(binstalk-fetchers)* Check the file name signed by quickinstall ([#2773](https://github.com/cargo-bins/cargo-binstall/pull/2773))

### Other

- Check that generated docs are up to date ([#2759](https://github.com/cargo-bins/cargo-binstall/pull/2759))
- Migrate to edition 2024 and raise library MSRVs ([#2756](https://github.com/cargo-bins/cargo-binstall/pull/2756))
- Adopt std APIs available at current MSRVs and deny warnings in CI ([#2755](https://github.com/cargo-bins/cargo-binstall/pull/2755))

## [0.10.53](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.52...binstalk-fetchers-v0.10.53) - 2026-10-31

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api

## [0.10.52](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.51...binstalk-fetchers-v0.10.52) - 2026-10-17

### Added

- add --dns to select the DNS resolver at runtime ([#2709](https://github.com/cargo-bins/cargo-binstall/pull/2709))

## [0.10.51](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.50...binstalk-fetchers-v0.10.51) - 2026-10-10

### Other

- updated the following local packages: binstalk-git-repo-api

## [0.10.50](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.49...binstalk-fetchers-v0.10.50) - 2026-10-02

### Other

- *(deps)* bump minisign-verify from 0.2.5 to 0.3.0 in the deps group ([#2690](https://github.com/cargo-bins/cargo-binstall/pull/2690))

## [0.10.49](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.48...binstalk-fetchers-v0.10.49) - 2026-09-26

### Other

- updated the following local packages: binstalk-downloader, binstalk-git-repo-api

## [0.10.48](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.47...binstalk-fetchers-v0.10.48) - 2026-09-05

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.47](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.46...binstalk-fetchers-v0.10.47) - 2026-08-22

### Added

- add --allow-insecure-http to permit plaintext HTTP ([#2635](https://github.com/cargo-bins/cargo-binstall/pull/2635))

## [0.10.46](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.45...binstalk-fetchers-v0.10.46) - 2026-07-24

### Other

- *(deps)* bump the deps group across 1 directory with 2 updates ([#2612](https://github.com/cargo-bins/cargo-binstall/pull/2612))

## [0.10.45](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.44...binstalk-fetchers-v0.10.45) - 2026-07-11

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.44](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.43...binstalk-fetchers-v0.10.44) - 2026-06-20

### Other

- *(deps)* bump the deps group with 2 updates ([#2589](https://github.com/cargo-bins/cargo-binstall/pull/2589))

## [0.10.43](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.42...binstalk-fetchers-v0.10.43) - 2026-06-06

### Other

- *(deps)* bump the deps group with 2 updates ([#2566](https://github.com/cargo-bins/cargo-binstall/pull/2566))

## [0.10.42](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.41...binstalk-fetchers-v0.10.42) - 2026-05-06

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.41](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.40...binstalk-fetchers-v0.10.41) - 2026-05-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.40](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.39...binstalk-fetchers-v0.10.40) - 2026-04-10

### Other

- *(deps)* bump the deps group with 2 updates ([#2525](https://github.com/cargo-bins/cargo-binstall/pull/2525))

## [0.10.39](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.38...binstalk-fetchers-v0.10.39) - 2026-03-21

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.38](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.37...binstalk-fetchers-v0.10.38) - 2026-02-28

### Other

- *(deps)* bump the deps group with 2 updates ([#2491](https://github.com/cargo-bins/cargo-binstall/pull/2491))

## [0.10.37](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.36...binstalk-fetchers-v0.10.37) - 2026-02-13

### Other

- *(deps)* bump bytes from 1.11.0 to 1.11.1 ([#2478](https://github.com/cargo-bins/cargo-binstall/pull/2478))

## [0.10.36](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.35...binstalk-fetchers-v0.10.36) - 2026-01-27

### Other

- Fix changelog format ([#2454](https://github.com/cargo-bins/cargo-binstall/pull/2454))

## [0.10.35](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.34...binstalk-fetchers-v0.10.35) - 2026-01-23

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.34](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.33...binstalk-fetchers-v0.10.34) - 2026-01-18

### Other

- *(deps)* bump the deps group with 8 updates ([#2424](https://github.com/cargo-bins/cargo-binstall/pull/2424))

## [0.10.33](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.32...binstalk-fetchers-v0.10.33) - 2025-12-27

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.32](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.31...binstalk-fetchers-v0.10.32) - 2025-12-20

### Other

- Replace doc_auto_cfg with doc_cfg ([#2402](https://github.com/cargo-bins/cargo-binstall/pull/2402))

## [0.10.31](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.30...binstalk-fetchers-v0.10.31) - 2025-12-05

### Other

- *(deps)* bump the deps group with 2 updates ([#2385](https://github.com/cargo-bins/cargo-binstall/pull/2385))

## [0.10.30](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.29...binstalk-fetchers-v0.10.30) - 2025-11-23

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.29](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.28...binstalk-fetchers-v0.10.29) - 2025-11-15

### Other

- *(deps)* bump bytes from 1.10.1 to 1.11.0 in the deps group ([#2371](https://github.com/cargo-bins/cargo-binstall/pull/2371))

## [0.10.28](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.27...binstalk-fetchers-v0.10.28) - 2025-11-09

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.27](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.26...binstalk-fetchers-v0.10.27) - 2025-10-25

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.26](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.25...binstalk-fetchers-v0.10.26) - 2025-10-24

### Other

- *(lints)* introduce typos-cli config in `Cargo.toml` and handle typos ([#2337](https://github.com/cargo-bins/cargo-binstall/pull/2337))

## [0.10.25](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.24...binstalk-fetchers-v0.10.25) - 2025-09-14

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.24](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.23...binstalk-fetchers-v0.10.24) - 2025-08-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.23](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.22...binstalk-fetchers-v0.10.23) - 2025-07-25

### Other

- *(deps)* bump tokio from 1.46.0 to 1.46.1 in the deps group ([#2222](https://github.com/cargo-bins/cargo-binstall/pull/2222))

## [0.10.22](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.21...binstalk-fetchers-v0.10.22) - 2025-06-21

### Added

- Add repository host Codeberg ([#2202](https://github.com/cargo-bins/cargo-binstall/pull/2202))

## [0.10.21](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.20...binstalk-fetchers-v0.10.21) - 2025-06-06

### Other

- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.20](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.19...binstalk-fetchers-v0.10.20) - 2025-05-30

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.19](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.18...binstalk-fetchers-v0.10.19) - 2025-05-16

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.18](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.17...binstalk-fetchers-v0.10.18) - 2025-04-05

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader, binstalk-git-repo-api

## [0.10.17](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.16...binstalk-fetchers-v0.10.17) - 2025-03-19

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.10.16](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.15...binstalk-fetchers-v0.10.16) - 2025-03-15

### Other

- *(deps)* bump the deps group with 2 updates ([#2084](https://github.com/cargo-bins/cargo-binstall/pull/2084))
- *(deps)* bump tokio from 1.43.0 to 1.44.0 in the deps group ([#2079](https://github.com/cargo-bins/cargo-binstall/pull/2079))

## [0.10.15](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.14...binstalk-fetchers-v0.10.15) - 2025-03-07

### Other

- *(deps)* bump the deps group with 3 updates ([#2072](https://github.com/cargo-bins/cargo-binstall/pull/2072))

## [0.10.14](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.13...binstalk-fetchers-v0.10.14) - 2025-02-28

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.10.13](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.12...binstalk-fetchers-v0.10.13) - 2025-02-11

### Other

- *(deps)* bump the deps group with 2 updates (#2044)

## [0.10.12](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.11...binstalk-fetchers-v0.10.12) - 2025-02-04

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.10.11](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.10...binstalk-fetchers-v0.10.11) - 2025-01-19

### Other

- update Cargo.lock dependencies

## [0.10.10](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.9...binstalk-fetchers-v0.10.10) - 2025-01-13

### Other

- update Cargo.lock dependencies

## [0.10.9](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.8...binstalk-fetchers-v0.10.9) - 2025-01-11

### Other

- *(deps)* bump the deps group with 3 updates (#2015)

## [0.10.8](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.7...binstalk-fetchers-v0.10.8) - 2025-01-04

### Other

- *(deps)* bump the deps group with 2 updates (#2010)

## [0.10.7](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.6...binstalk-fetchers-v0.10.7) - 2024-12-14

### Other

- *(deps)* bump the deps group with 2 updates (#1997)

## [0.10.6](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.5...binstalk-fetchers-v0.10.6) - 2024-11-29

### Other

- Upgrade transitive dependencies ([#1985](https://github.com/cargo-bins/cargo-binstall/pull/1985))

## [0.10.5](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.4...binstalk-fetchers-v0.10.5) - 2024-11-23

### Other

- *(deps)* bump the deps group with 2 updates ([#1981](https://github.com/cargo-bins/cargo-binstall/pull/1981))

## [0.10.4](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.3...binstalk-fetchers-v0.10.4) - 2024-11-09

### Other

- *(deps)* bump the deps group with 3 updates ([#1966](https://github.com/cargo-bins/cargo-binstall/pull/1966))

## [0.10.3](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.2...binstalk-fetchers-v0.10.3) - 2024-11-05

### Other

- *(deps)* bump the deps group with 3 updates ([#1954](https://github.com/cargo-bins/cargo-binstall/pull/1954))

## [0.10.2](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.1...binstalk-fetchers-v0.10.2) - 2024-11-02

### Other

- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.10.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.10.0...binstalk-fetchers-v0.10.1) - 2024-10-12

### Other

- updated the following local packages: binstalk-git-repo-api

## [0.10.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.9.1...binstalk-fetchers-v0.10.0) - 2024-09-11

### Other

- report to new stats server (with status) ([#1912](https://github.com/cargo-bins/cargo-binstall/pull/1912))
- Improve quickinstall telemetry failure message ([#1910](https://github.com/cargo-bins/cargo-binstall/pull/1910))

## [0.9.1](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.9.0...binstalk-fetchers-v0.9.1) - 2024-08-12

### Other
- updated the following local packages: binstalk-downloader, binstalk-downloader

## [0.9.0](https://github.com/cargo-bins/cargo-binstall/compare/binstalk-fetchers-v0.8.0...binstalk-fetchers-v0.9.0) - 2024-08-10

### Other
- updated the following local packages: binstalk-types, binstalk-downloader, binstalk-downloader
