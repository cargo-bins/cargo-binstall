# Command-Line Help for `cargo-binstall`

This document contains the help content for the `cargo-binstall` command-line program.

**Command Overview:**

* [`cargo-binstall`↴](#cargo-binstall)

## `cargo-binstall`

Install a Rust binary... from binaries!

**Usage:** `cargo-binstall [OPTIONS] [crate[@version]]...`

License: GPLv3. Source available at https://github.com/cargo-bins/cargo-binstall

Some crate installation strategies may collect anonymized usage statistics by default. If you prefer not to participate on such data collection, you can opt out by using the `--disable-telemetry` flag or its associated environment variable. For more details about this data collection, please refer to the mentioned flag or the project's README file

###### **Arguments:**

* `<crate[@version]>` — Packages to install.

   Syntax: `crate[@version]`

   Each value is either a crate name alone, or a crate name followed by @ and the version to install. The version syntax is as with the --version option.

   When multiple names are provided, the --version option and override option `--manifest-path` and `--git` are unavailable due to ambiguity.

   If duplicate names are provided, the last one (and its version requirement) is kept.

###### **Options:**

* `--version <VERSION>` — Package version to install.

   Takes either an exact semver version or a semver version requirement expression, which will be resolved to the highest matching version available.

   Cannot be used when multiple packages are installed at once, use the attached version syntax in that case.
* `--targets <TRIPLE>` — Override binary target set.

   Binstall is able to look for binaries for several targets, installing the first one it finds in the order the targets were given. For example, on a 64-bit glibc Linux distribution, the default is to look first for a `x86_64-unknown-linux-gnu` binary, then for a `x86_64-unknown-linux-musl` binary. However, on a musl system, the gnu version will not be considered.

   On Linux, a binary found for a detected target is skipped if it can't run on this system: if its dynamic loader is missing (e.g. a dynamically linked musl binary on a glibc system), or it needs a newer glibc than the system has. Targets given with this option are not checked.

   This option takes a comma-separated list of target triples, which will be tried in order. They override the default list, which is detected automatically from the current platform.

   If falling back to installing from source, the first target will be used.
* `--bin <BINARY>` — Install only the specified binaries.

   This mirrors the equivalent argument in `cargo install --bin`.

   If omitted, all binaries are installed.
* `--manifest-path <PATH>` — Override Cargo.toml package manifest path.

   This skips searching crates.io for a manifest and uses the specified path directly, useful for debugging and when adding Binstall support. This may be either the path to the folder containing a Cargo.toml file, or the Cargo.toml file itself.

   Building from source uses that directory too. If the file has another name than Cargo.toml, Cargo can't build it, and the crate is built from the registry. So is an exact version other than the one in the file.

   This option cannot be used with `--git`.
* `--git <URL>` — Override how to fetch Cargo.toml package manifest.

   This skips searching crates.io and instead clones the repository specified and runs as if `--manifest-path $cloned_repo` is passed to binstall.

   This option cannot be used with `--manifest-path`.
* `--branch <BRANCH>` — Branch to use when installing from git.

   Requires `--git`. Only the tip of the branch is fetched.
* `--tag <TAG>` — Tag to use when installing from git.

   Requires `--git`. Only the tagged commit is fetched.
* `--rev <SHA>` — Specific commit to use when installing from git.

   Requires `--git`. A full commit hash or a full ref name such as `refs/pull/1/head` is fetched on its own; anything else, e.g. an abbreviated commit hash, needs the whole history of every branch and tag, which is much slower.
* `--bin-dir <BIN_DIR>` — Path template for binary files in packages

   It is the path of the binary inside of the package, or of the dir holding it, not where it is installed: that is `--install-path`.

   Overrides the Cargo.toml package manifest bin-dir.
* `--pkg-fmt <PKG_FMT>` — Format for package downloads

   Overrides the Cargo.toml package manifest pkg-fmt.

   The available package formats are:

   - tar: download format is TAR (uncompressed)

   - tbz2: Download format is TAR + Bzip2

   - tgz: Download format is TGZ (TAR + GZip)

   - txz: Download format is TAR + XZ

   - tzstd: Download format is TAR + Zstd

   - zip: Download format is Zip

   - bin: Download format is raw / binary

   - gz: Download format is a single binary compressed with GZip, not a TAR

   - bz2: Download format is a single binary compressed with Bzip2, not a TAR

   - xz: Download format is a single binary compressed with XZ, not a TAR

   - zst: Download format is a single binary compressed with Zstd, not a TAR
* `--pkg-url <TEMPLATE>` — URL template for package downloads

   Overrides the Cargo.toml package manifest pkg-url.
* `--aliases <BIN:ALIAS>` — Extra names to symlink to an installed binary, as `BIN:ALIAS`

   Overrides the Cargo.toml package manifest `binary.BIN.aliases` of each BIN named here.

   Multiple aliases are separated by commas, e.g. `--aliases bin-a:a,bin-b:b`. `cargo install` can't create aliases, so it is an error if the crate has to be installed from source.

   Only valid when installing a single crate.
* `--rate-limit <LIMIT>` — Override the rate limit duration.

   By default, cargo-binstall allows one request per 10 ms to each host.

   The limit applies to each host separately, e.g. a host that rate-limits cargo-binstall (and makes it back off) does not slow down requests to other hosts.

   Example:

   - `6`: Set the duration to 6ms, allows one request per 6 ms to each host.

   - `6/2`: Set the duration to 6ms and request_count to 2, allows 2 requests per 6ms to each host.

   Both duration and request count must not be 0.

  Default value: `10/1`
* `--strategies <STRATEGIES>` — Specify the strategies to be used, binstall will run the strategies specified in order.

   If this option is specified, then cargo-binstall will ignore `disabled-strategies` in `package.metadata` in the cargo manifest of the installed packages.

   Default value is "crate-meta-data,quick-install,compile".

  Possible values: `crate-meta-data`, `quick-install`, `compile`

* `--disable-strategies <STRATEGIES>` — Disable the strategies specified. If a strategy is specified in `--strategies` and `--disable-strategies`, then it will be removed.

   If `--strategies` is not specified, then the strategies specified in this option will be merged with the  disabled-strategies` in `package.metadata` in the cargo manifest of the installed packages.

  Possible values: `crate-meta-data`, `quick-install`, `compile`

* `--no-discover-github-token` — If `--github-token` or environment variable `GITHUB_TOKEN`/`GH_TOKEN` is not specified, then cargo-binstall will try to get a github token from `$HOME/.git-credentials`, `$XDG_CONFIG_HOME/git/credentials`, `gh auth token` or `git credential fill` by default.

   This option can be used to disable that behavior.
* `--maximum-resolution-timeout <TIMEOUT>` — Maximum time each resolution (one for each possible target and each strategy), in seconds

  Default value: `15`
* `--http-timeout <SECS>` — How long to wait for a connection, and for a response or a download to make progress, before giving up on a request, in seconds. `0` turns it off.

   Can also be set with the `CARGO_HTTP_TIMEOUT` environment variable. Defaults to Cargo's `http.timeout`, then the `HTTP_TIMEOUT` environment variable, then 30 seconds.

   A request that timed out, failed to connect or got a transient error status is retried twice, or as often as Cargo's `net.retry` (or the `CARGO_NET_RETRY` environment variable) says.
* `--versioned` — Install each binary with its version in the name, such as `foo-v1.2.3`, and a symlink `foo` to it.

   Ignored for a crate that is built from source.
* `--no-versioned` — Install binaries only under their own name. This is the default
* `--dry-run` — Dry run, fetch and show changes without installing binaries
* `-y`, `--no-confirm` — Disable interactive mode / confirmation prompts
* `--no-cleanup` — Do not cleanup temporary files
* `--continue-on-failure` — Continue installing other crates even if one of the crate failed to install
* `--no-track` — By default, binstall keeps track of the installed packages with metadata files stored in the installation root directory.

   This flag tells binstall not to use or create that file.

   With this flag, binstall will refuse to overwrite any existing files unless the `--force` flag is used.

   This also disables binstall’s ability to protect against multiple concurrent invocations of binstall installing at the same time.

   This flag will also be passed to `cargo-install` if it is invoked.
* `--disable-telemetry` — Disable statistics collection on popular crates.

   Strategy quick-install (can be disabled via --disable-strategies) collects statistics of popular crates by default, by sending the crate, version, target and status to https://cargo-quickinstall-stats-server.fly.dev/record-install
* `--install-path <PATH>` — Install prebuilt binaries in a custom location.

   By default, binaries are installed to the global location `$CARGO_HOME/bin`, and global metadata files are updated with the package information. Specifying another path here switches over to a "local" install, where binaries are installed at the path given, and the global metadata files are not updated.

   This option has no effect if the package is installed from source. To install a package from source to a specific path, without Cargo metadata use `--root <PATH> --no-track`.
* `--root <ROOT>` — Install binaries with a custom cargo root.

   By default, we use `$CARGO_INSTALL_ROOT` or `$CARGO_HOME` as the cargo root and global metadata files are updated with the package information.

   Specifying another path here would install the binaries and update the metadata files inside the path you specified.

   NOTE that `--install-path` takes precedence over this option.
* `--index <INDEX>` — The URL of the registry index to use.

   If the registry requires authentication, the token comes from `registry.global-credential-providers`: only use an index you trust with that token. `cargo:token` has none for an index: use `--registry` for a token of `cargo login` or `CARGO_REGISTRIES_<NAME>_TOKEN`.

   Cannot be used with `--registry`.
* `--registry <REGISTRY>` — Name of the registry to use. Registry names are defined in Cargo configuration files <https://doc.rust-lang.org/cargo/reference/config.html>.

   If not specified on the command line or via an environment variable, the default registry is used. This is controlled by the `registry.default` key in `.cargo/config.toml`. If that key is not set, the default is `crates.io`.

   If a registry name is provided, Cargo first checks the environment variable `CARGO_REGISTRIES_{registry_name}_INDEX` for the index URL. If that is not set, it falls back to the `registries.<name>.index` key in `.cargo/config.toml`.

   If the registry requires authentication, the token comes from the credential providers configured for Cargo <https://doc.rust-lang.org/cargo/reference/registry-authentication.html>: `cargo:token`, `cargo:token-from-stdout` and external providers are supported, while `cargo:wincred`, `cargo:macos-keychain` and `cargo:libsecret` are not yet.

   Cannot be combined with `--index`.
* `--min-publish-age <AGE>` — Only install a version of the crate published at least this long ago, as a cooldown against freshly published malicious releases.

   Uses the same syntax as Cargo's `registry.global-min-publish-age`: `0` to disable it, or an integer followed by `seconds`, `minutes`, `hours`, `days`, `weeks` or `months`, e.g. `7 days`.

   Newer versions matching the version requirement are skipped, and it is an error if all of them are too new. Versions without a publish time in the registry index are not affected.

   Disabled by default, since `cargo install` does not honor Cargo's `min-publish-age` config for the installed crate either. It does not apply to `--manifest-path` or `--git`.

   It is forwarded to the `cargo install` fallback via `--config`, but cargo 1.100 ignores it there, so the dependencies built by the fallback are not filtered.
* `--max-unpack-size <SIZE>` — The most extracting a package may write to disk, plus what it keeps in memory of the package's layout, against decompression bombs.

   A number of bytes, optionally followed by `KiB`, `MiB`, `GiB` or `TiB` (or `K`, `M`, `G`, `T`), e.g. `4GiB`, or `unlimited`.

  Default value: `2GiB`
* `--locked` — This option will be passed through to all `cargo-install` invocations.

   It will require `Cargo.lock` to be up to date.

   Since Rust 1.100, `cargo install` uses the `Cargo.lock` packaged in the crate by default and this flag no longer changes its dependency resolution.
* `--features <FEATURES>` — Activate the specified features when installing from source.

   This mirrors the equivalent argument in `cargo install --features`.

   This only takes effect when falling back to `cargo install`; prebuilt binaries are unaffected, since they are built ahead of time with a fixed set of features.
* `--no-default-features` — Do not activate the `default` feature when installing from source.

   This mirrors the equivalent argument in `cargo install --no-default-features`.

   Like `--features`, this only takes effect when falling back to `cargo install`; prebuilt binaries are unaffected.
* `--all-features` — Activate all available features when installing from source.

   This mirrors the equivalent argument in `cargo install --all-features`.

   Like `--features`, this only takes effect when falling back to `cargo install`; prebuilt binaries are unaffected.
* `--force` — Force a crate to be installed even if it is already installed
* `--min-tls-version <VERSION>` — Require a minimum TLS version from remote endpoints.

   Defaults to Cargo's `http.ssl-version` (or the `CARGO_HTTP_SSL_VERSION` environment variable), then 1.2. The highest version available to both this client and the remote server is negotiated.

  Possible values: `1.2`, `1.3`

* `--allow-insecure-http` — Allow plaintext HTTP requests to remote endpoints.

   The default is to only allow HTTPS, rejecting any plaintext HTTP url. This option relaxes that so registries, git repositories and download urls served over plain HTTP can be used, which is handy for talking to a local registry during testing.

   Note that this is insecure and not recommended outside of testing.
* `--dns <RESOLVER>` — Select the DNS resolver used for all network requests.

   `hickory` uses the built-in hickory-dns resolver, which reads the system nameservers itself and falls back to public DNS. It also validates each name with DNSSEC in the background, without delaying the lookup, and may warn about answers that fail validation; validation is skipped when the nameservers serve no DNSSEC records or it times out. It does not protect against forged answers (HTTPS certificate checks do). `system` uses the operating system's resolver (`getaddrinfo`, or `GetAddrInfoExW` on Windows) instead, which helps on hosts where hickory-dns cannot resolve names, for example behind some VPNs or in containers that rely on NSS. The value can also be set with the `BINSTALL_DNS` environment variable.

   `hickory` is only available when cargo-binstall was built with the `trust-dns` feature (enabled by default on Linux release binaries); without it `system` is the only resolver.

  Default value: `hickory`

  Possible values: `system`, `hickory`

* `--root-certificates <PATH>` — Specify the root certificates to use for https connections, in addition to default system-wide ones and Cargo's `http.cainfo` (or the `CARGO_HTTP_CAINFO` environment variable)
* `--mirror <FROM=TO>` — Send requests for urls under `FROM` to `TO` instead, e.g. a mirror or an Artifactory remote repository in a network that cannot reach GitHub. Can be given multiple times.

   For example `--mirror https://github.com/=https://artifactory.example.com/artifactory/github/` downloads `https://github.com/o/r/releases/download/v1/a.tgz` from `https://artifactory.example.com/artifactory/github/o/r/releases/download/v1/a.tgz`. QuickInstall also needs `https://raw.githubusercontent.com/`.

   `FROM` matches whole path segments, and the mirror with the longest `FROM` wins. The mirror must follow the redirects of the host it mirrors, e.g. of a renamed repository, and serve the content itself rather than redirect to that host.

   Tokens for `FROM`, such as the GitHub token, are not sent to the mirror, and the GitHub API is not used for packages behind one; credentials in `TO` (`https://user:password@host/`) are sent to it as basic auth instead. Without them, the token of a cargo registry on the same host is sent, though external credential providers are not asked for it, or else the login and password of the host in netrc (`$NETRC` or `~/.netrc`) as basic auth. A 401 from the mirror is an error, rather than a missing package.

   Only requests binstall makes itself are mirrored, not those of `git` for a git registry nor those of `cargo install` when falling back to it.

   `BINSTALL_MIRRORS` takes space separated mirrors. They can also be set in binstall.toml, as a `[mirrors]` table of `"FROM" = "TO"`, which mirrors given here replace.
* `--json-output` — Print logs in json format to be parsable
* `--github-token <TOKEN>` — Provide the github token for accessing the restful API of api.github.com

   Fallback to environment variable `GITHUB_TOKEN` if this option is not specified (which is also shown by clap's auto generated doc below), or try environment variable `GH_TOKEN`, which is also used by `gh` cli, if that is not specified or is empty.

   If none of them are present, then binstall will try to get a github token from `$HOME/.git-credentials`, `$XDG_CONFIG_HOME/git/credentials`, `gh auth token` or `git credential fill`, unless `--no-discover-github-token` is specified.
* `--only-signed` — Only install packages that are signed

   The default is to verify signatures if they are available, but to allow unsigned packages as well, except from QuickInstall, whose packages must be signed and attested.

   Packages of crates without signing information are accepted if they were downloaded from a GitHub release and have a valid GitHub artifact attestation from the repository.
* `--skip-signatures` — Don't check any signatures

   The default is to verify signatures if they are available. This option disables that behaviour entirely, which will also stop downloading signature files in the first place.

   Note that this is insecure and not recommended outside of testing.
* `--settings <SETTINGS>` — Custom settings file

   The default is to read a binstall.toml file from CARGO_HOME or the cargo root directory.

   If a file is not found at the path provided, one will be created with the defaults.
* `-V` — Print version information
* `--log-level <LEVEL>` — Utility log level

   Set to `trace` to print very low priority, often extremely verbose information.

   Set to `debug` when submitting a bug report.

   Set to `info` to only print useful information.

   Set to `warn` to only print on hazardous situations.

   Set to `error` to only print serious errors.

   Set to `off` to disable logging completely, this will also disable output from `cargo-install`.

   If `--log-level` is not specified on cmdline, then cargo-binstall will try to read environment variable `BINSTALL_LOG_LEVEL` and interpret it as a log-level.
* `-v`, `--verbose` — Implies `--log-level debug` and it can also be used with `--version` to print out verbose information,
* `-q`, `--quiet` — Equivalent to setting `log_level` to `off`.

   This would override the `log_level`.
* `--list` — List installed crates and their installation methods (binstall, cargo install, local path, drifted)
* `--prune` — Prune stale or drifted binstall records for uninstalled or recompiled packages
* `--completions <SHELL>` — Print shell completions for the given shell to stdout and exit

  Possible values: `bash`, `elvish`, `fish`, `powershell`, `zsh`




<hr/>

<small><i>
    This document was generated automatically by
    <a href="https://crates.io/crates/clap-markdown"><code>clap-markdown</code></a>.
</i></small>

