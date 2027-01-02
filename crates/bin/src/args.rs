use std::{
    collections::BTreeMap,
    convert::Infallible,
    env,
    ffi::OsString,
    fmt, mem,
    num::{NonZeroU16, NonZeroU64, ParseIntError},
    path::PathBuf,
    str::FromStr,
    time::Duration,
};

use binstalk::ops::resolve::{CrateName, VersionReqExt};
use binstalk_downloader::remote;
use binstalk_manifests::cargo_toml_binstall::{BinaryMeta, PkgFmt, PkgOverride, Strategy};
use binstalk_registry::RegistryBuilder;
use binstalk_types::SecretString;
use clap::{CommandFactory, Parser, ValueEnum, builder::PossibleValue, error::ErrorKind};
use clap_complete::Shell;
use compact_str::CompactString;
use log::LevelFilter;
use semver::VersionReq;
use strum::EnumCount;
use zeroize::Zeroizing;

#[derive(Debug, Parser)]
#[clap(
    version,
    about = "Install a Rust binary... from binaries!",
    after_long_help =
        "License: GPLv3. Source available at https://github.com/cargo-bins/cargo-binstall\n\n\
        Some crate installation strategies may collect anonymized usage statistics by default. \
        If you prefer not to participate on such data collection, you can opt out by using the \
        `--disable-telemetry` flag or its associated environment variable. For more details \
        about this data collection, please refer to the mentioned flag or the project's README \
        file",
    arg_required_else_help(true),
    // Avoid conflict with version_req
    disable_version_flag(true),
    styles = clap_cargo::style::CLAP_STYLING,
)]
pub struct Args {
    /// Packages to install.
    ///
    /// Syntax: `crate[@version]`
    ///
    /// Each value is either a crate name alone, or a crate name followed by @ and the version to
    /// install. The version syntax is as with the --version option.
    ///
    /// When multiple names are provided, the --version option and override option
    /// `--manifest-path` and `--git` are unavailable due to ambiguity.
    ///
    /// If duplicate names are provided, the last one (and its version requirement)
    /// is kept.
    #[clap(
        help_heading = "Package selection",
        value_name = "crate[@version]",
        required_unless_present_any = ["version", "self_install", "help", "list", "prune", "completions"],
    )]
    pub(crate) crate_names: Vec<CrateName>,

    /// Package version to install.
    ///
    /// Takes either an exact semver version or a semver version requirement expression, which will
    /// be resolved to the highest matching version available.
    ///
    /// Cannot be used when multiple packages are installed at once, use the attached version
    /// syntax in that case.
    #[clap(
        help_heading = "Package selection",
        long = "version",
        value_parser(VersionReq::parse_from_cli),
        value_name = "VERSION"
    )]
    pub(crate) version_req: Option<VersionReq>,

    /// Override binary target set.
    ///
    /// Binstall is able to look for binaries for several targets, installing the first one it finds
    /// in the order the targets were given. For example, on a 64-bit glibc Linux distribution, the
    /// default is to look first for a `x86_64-unknown-linux-gnu` binary, then for a
    /// `x86_64-unknown-linux-musl` binary. However, on a musl system, the gnu version will not be
    /// considered.
    ///
    /// On Linux, a binary found for a detected target is skipped if it can't run on this system:
    /// if its dynamic loader is missing (e.g. a dynamically linked musl binary on a glibc system),
    /// or it needs a newer glibc than the system has. Targets given with this option are not
    /// checked.
    ///
    /// This option takes a comma-separated list of target triples, which will be tried in order.
    /// They override the default list, which is detected automatically from the current platform.
    ///
    /// If falling back to installing from source, the first target will be used.
    #[clap(
        help_heading = "Package selection",
        alias = "target",
        long,
        value_name = "TRIPLE",
        value_delimiter = ',',
        env = "CARGO_BUILD_TARGET"
    )]
    pub(crate) targets: Option<Vec<String>>,

    /// Install only the specified binaries.
    ///
    /// This mirrors the equivalent argument in `cargo install --bin`.
    ///
    /// If omitted, all binaries are installed.
    #[clap(
        help_heading = "Package selection",
        long,
        value_name = "BINARY",
        num_args = 1..,
        action = clap::ArgAction::Append
    )]
    pub(crate) bin: Option<Vec<CompactString>>,

    /// Override Cargo.toml package manifest path.
    ///
    /// This skips searching crates.io for a manifest and uses the specified path directly, useful
    /// for debugging and when adding Binstall support. This may be either the path to the folder
    /// containing a Cargo.toml file, or the Cargo.toml file itself.
    ///
    /// Building from source uses that directory too. If the file has another name than Cargo.toml,
    /// Cargo can't build it, and the crate is built from the registry. So is an exact version
    /// other than the one in the file.
    ///
    /// This option cannot be used with `--git`.
    #[clap(help_heading = "Overrides", long, value_name = "PATH")]
    pub(crate) manifest_path: Option<PathBuf>,

    #[cfg(feature = "git")]
    /// Override how to fetch Cargo.toml package manifest.
    ///
    /// This skips searching crates.io and instead clones the repository specified and
    /// runs as if `--manifest-path $cloned_repo` is passed to binstall.
    ///
    /// This option cannot be used with `--manifest-path`.
    #[clap(
        help_heading = "Overrides",
        long,
        conflicts_with("manifest_path"),
        value_name = "URL"
    )]
    pub(crate) git: Option<remote::Url>,

    #[cfg(feature = "git")]
    /// Branch to use when installing from git.
    ///
    /// Requires `--git`. Only the tip of the branch is fetched.
    #[clap(
        help_heading = "Overrides",
        long,
        requires("git"),
        conflicts_with_all = ["tag", "rev"],
        value_name = "BRANCH"
    )]
    pub(crate) branch: Option<CompactString>,

    #[cfg(feature = "git")]
    /// Tag to use when installing from git.
    ///
    /// Requires `--git`. Only the tagged commit is fetched.
    #[clap(
        help_heading = "Overrides",
        long,
        requires("git"),
        conflicts_with_all = ["branch", "rev"],
        value_name = "TAG"
    )]
    pub(crate) tag: Option<CompactString>,

    #[cfg(feature = "git")]
    /// Specific commit to use when installing from git.
    ///
    /// Requires `--git`. A full commit hash or a full ref name such as
    /// `refs/pull/1/head` is fetched on its own; anything else, e.g. an
    /// abbreviated commit hash, needs the whole history of every branch and
    /// tag, which is much slower.
    #[clap(
        help_heading = "Overrides",
        long,
        requires("git"),
        conflicts_with_all = ["branch", "tag"],
        value_name = "SHA"
    )]
    pub(crate) rev: Option<CompactString>,

    /// Path template for binary files in packages
    ///
    /// It is the path of the binary inside of the package, or of the dir
    /// holding it, not where it is installed: that is `--install-path`.
    ///
    /// Overrides the Cargo.toml package manifest bin-dir.
    #[clap(help_heading = "Overrides", long)]
    pub(crate) bin_dir: Option<String>,

    /// Format for package downloads
    ///
    /// Overrides the Cargo.toml package manifest pkg-fmt.
    ///
    /// The available package formats are:
    ///
    /// - tar: download format is TAR (uncompressed)
    ///
    /// - tbz2: Download format is TAR + Bzip2
    ///
    /// - tgz: Download format is TGZ (TAR + GZip)
    ///
    /// - txz: Download format is TAR + XZ
    ///
    /// - tzstd: Download format is TAR + Zstd
    ///
    /// - zip: Download format is Zip
    ///
    /// - bin: Download format is raw / binary
    ///
    /// - gz: Download format is a single binary compressed with GZip, not a TAR
    ///
    /// - bz2: Download format is a single binary compressed with Bzip2, not a TAR
    ///
    /// - xz: Download format is a single binary compressed with XZ, not a TAR
    ///
    /// - zst: Download format is a single binary compressed with Zstd, not a TAR
    #[clap(help_heading = "Overrides", long, value_name = "PKG_FMT")]
    pub(crate) pkg_fmt: Option<PkgFmt>,

    /// URL template for package downloads
    ///
    /// Overrides the Cargo.toml package manifest pkg-url.
    #[clap(help_heading = "Overrides", long, value_name = "TEMPLATE")]
    pub(crate) pkg_url: Option<String>,

    /// Extra names to symlink to an installed binary, as `BIN:ALIAS`
    ///
    /// Overrides the Cargo.toml package manifest `binary.BIN.aliases` of each
    /// BIN named here.
    ///
    /// Multiple aliases are separated by commas, e.g. `--aliases bin-a:a,bin-b:b`.
    /// `cargo install` can't create aliases, so it is an error if the crate has
    /// to be installed from source.
    ///
    /// Only valid when installing a single crate.
    #[clap(
        help_heading = "Overrides",
        long,
        value_name = "BIN:ALIAS",
        value_delimiter = ','
    )]
    pub(crate) aliases: Vec<BinAlias>,

    /// Override the rate limit duration.
    ///
    /// By default, cargo-binstall allows one request per 10 ms to each host.
    ///
    /// The limit applies to each host separately, e.g. a host that
    /// rate-limits cargo-binstall (and makes it back off) does not slow
    /// down requests to other hosts.
    ///
    /// Example:
    ///
    ///  - `6`: Set the duration to 6ms, allows one request per 6 ms to each
    ///    host.
    ///
    ///  - `6/2`: Set the duration to 6ms and request_count to 2,
    ///    allows 2 requests per 6ms to each host.
    ///
    /// Both duration and request count must not be 0.
    #[clap(
        help_heading = "Overrides",
        long,
        default_value_t = RateLimit::default(),
        env = "BINSTALL_RATE_LIMIT",
        value_name = "LIMIT",
    )]
    pub(crate) rate_limit: RateLimit,

    /// Specify the strategies to be used,
    /// binstall will run the strategies specified in order.
    ///
    /// If this option is specified, then cargo-binstall will ignore
    /// `disabled-strategies` in `package.metadata` in the cargo manifest
    /// of the installed packages.
    ///
    /// Default value is "crate-meta-data,quick-install,compile".
    #[clap(
        help_heading = "Overrides",
        long,
        value_delimiter(','),
        env = "BINSTALL_STRATEGIES"
    )]
    pub(crate) strategies: Vec<StrategyWrapped>,

    /// Disable the strategies specified.
    /// If a strategy is specified in `--strategies` and `--disable-strategies`,
    /// then it will be removed.
    ///
    /// If `--strategies` is not specified, then the strategies specified in this
    /// option will be merged with the  disabled-strategies` in `package.metadata`
    /// in the cargo manifest of the installed packages.
    #[clap(
        help_heading = "Overrides",
        long,
        value_delimiter(','),
        env = "BINSTALL_DISABLE_STRATEGIES",
        value_name = "STRATEGIES"
    )]
    pub(crate) disable_strategies: Vec<StrategyWrapped>,

    /// If `--github-token` or environment variable `GITHUB_TOKEN`/`GH_TOKEN`
    /// is not specified, then cargo-binstall will try to get a github token from
    /// `$HOME/.git-credentials`, `$XDG_CONFIG_HOME/git/credentials`, `gh auth token`
    /// or `git credential fill` by default.
    ///
    /// This option can be used to disable that behavior.
    #[clap(
        help_heading = "Overrides",
        long,
        env = "BINSTALL_NO_DISCOVER_GITHUB_TOKEN"
    )]
    pub(crate) no_discover_github_token: bool,

    /// Maximum time each resolution (one for each possible target and each strategy), in seconds.
    #[clap(
        help_heading = "Overrides",
        long,
        env = "BINSTALL_MAXIMUM_RESOLUTION_TIMEOUT",
        default_value_t = NonZeroU16::new(15).unwrap(),
        value_name = "TIMEOUT"
    )]
    pub(crate) maximum_resolution_timeout: NonZeroU16,

    /// How long to wait for a connection, and for a response or a download to
    /// make progress, before giving up on a request, in seconds. `0` turns it off.
    ///
    /// Can also be set with the `CARGO_HTTP_TIMEOUT` environment variable.
    /// Defaults to Cargo's `http.timeout`, then the `HTTP_TIMEOUT` environment
    /// variable, then 30 seconds.
    ///
    /// A request that timed out, failed to connect or got a transient error status
    /// is retried twice, or as often as Cargo's `net.retry` (or the `CARGO_NET_RETRY`
    /// environment variable) says.
    #[clap(help_heading = "Overrides", long, value_name = "SECS")]
    pub(crate) http_timeout: Option<u64>,

    /// Install each binary with its version in the name, such as `foo-v1.2.3`, and a
    /// symlink `foo` to it.
    ///
    /// Ignored for a crate that is built from source.
    #[clap(help_heading = "Options", long)]
    pub(crate) versioned: bool,

    /// Install binaries only under their own name. This is the default.
    #[clap(help_heading = "Options", long, overrides_with = "versioned")]
    pub(crate) no_versioned: bool,

    /// Deprecated, use `--no-versioned`.
    #[clap(long, hide = true, overrides_with = "versioned")]
    pub(crate) no_symlinks: bool,

    /// Dry run, fetch and show changes without installing binaries.
    // These don't support it, so refuse it rather than make changes.
    #[clap(
        help_heading = "Options",
        long,
        conflicts_with_all = ["prune", "self_install"]
    )]
    pub(crate) dry_run: bool,

    /// Disable interactive mode / confirmation prompts.
    #[clap(
        help_heading = "Options",
        short = 'y',
        long,
        env = "BINSTALL_NO_CONFIRM"
    )]
    pub(crate) no_confirm: bool,

    /// Do not cleanup temporary files.
    #[clap(help_heading = "Options", long)]
    pub(crate) no_cleanup: bool,

    /// Continue installing other crates even if one of the crate failed to install.
    #[clap(help_heading = "Options", long)]
    pub(crate) continue_on_failure: bool,

    /// By default, binstall keeps track of the installed packages with metadata files
    /// stored in the installation root directory.
    ///
    /// This flag tells binstall not to use or create that file.
    ///
    /// With this flag, binstall will refuse to overwrite any existing files unless the
    /// `--force` flag is used.
    ///
    /// This also disables binstall’s ability to protect against multiple concurrent
    /// invocations of binstall installing at the same time.
    ///
    /// This flag will also be passed to `cargo-install` if it is invoked.
    #[clap(help_heading = "Options", long)]
    pub(crate) no_track: bool,

    /// Disable statistics collection on popular crates.
    ///
    /// Strategy quick-install (can be disabled via --disable-strategies) collects
    /// statistics of popular crates by default, by sending the crate, version, target
    /// and status to https://cargo-quickinstall-stats-server.fly.dev/record-install
    #[clap(help_heading = "Options", long, env = "BINSTALL_DISABLE_TELEMETRY")]
    pub(crate) disable_telemetry: bool,

    /// Install prebuilt binaries in a custom location.
    ///
    /// By default, binaries are installed to the global location `$CARGO_HOME/bin`, and global
    /// metadata files are updated with the package information. Specifying another path here
    /// switches over to a "local" install, where binaries are installed at the path given, and the
    /// global metadata files are not updated.
    ///
    /// This option has no effect if the package is installed from source. To install a package
    /// from source to a specific path, without Cargo metadata use `--root <PATH> --no-track`.
    #[clap(help_heading = "Options", long, value_name = "PATH")]
    pub(crate) install_path: Option<PathBuf>,

    /// Install binaries with a custom cargo root.
    ///
    /// By default, we use `$CARGO_INSTALL_ROOT` or `$CARGO_HOME` as the
    /// cargo root and global metadata files are updated with the
    /// package information.
    ///
    /// Specifying another path here would install the binaries and update
    /// the metadata files inside the path you specified.
    ///
    /// NOTE that `--install-path` takes precedence over this option.
    #[clap(help_heading = "Options", long, alias = "roots")]
    pub(crate) root: Option<PathBuf>,

    /// The URL of the registry index to use.
    ///
    /// If the registry requires authentication, the token comes from
    /// `registry.global-credential-providers`: only use an index you trust
    /// with that token. `cargo:token` has none for an index: use `--registry`
    /// for a token of `cargo login` or `CARGO_REGISTRIES_<NAME>_TOKEN`.
    ///
    /// Cannot be used with `--registry`.
    #[clap(help_heading = "Options", long)]
    pub(crate) index: Option<RegistryBuilder>,

    /// Name of the registry to use. Registry names are defined in Cargo
    /// configuration files <https://doc.rust-lang.org/cargo/reference/config.html>.
    ///
    /// If not specified on the command line or via an environment variable, the
    /// default registry is used. This is controlled by the `registry.default` key
    /// in `.cargo/config.toml`. If that key is not set, the default is `crates.io`.
    ///
    /// If a registry name is provided, Cargo first checks the environment variable
    /// `CARGO_REGISTRIES_{registry_name}_INDEX` for the index URL. If that is not
    /// set, it falls back to the `registries.<name>.index` key in `.cargo/config.toml`.
    ///
    /// If the registry requires authentication, the token comes from the
    /// credential providers configured for Cargo
    /// <https://doc.rust-lang.org/cargo/reference/registry-authentication.html>:
    /// `cargo:token`, `cargo:token-from-stdout` and external providers are
    /// supported, while `cargo:wincred`, `cargo:macos-keychain` and
    /// `cargo:libsecret` are not yet.
    ///
    /// Cannot be combined with `--index`.
    #[clap(
        help_heading = "Options",
        long,
        env = "CARGO_REGISTRY_DEFAULT",
        conflicts_with("index")
    )]
    pub(crate) registry: Option<CompactString>,

    /// Only install a version of the crate published at least this long ago,
    /// as a cooldown against freshly published malicious releases.
    ///
    /// Uses the same syntax as Cargo's `registry.global-min-publish-age`:
    /// `0` to disable it, or an integer followed by `seconds`, `minutes`,
    /// `hours`, `days`, `weeks` or `months`, e.g. `7 days`.
    ///
    /// Newer versions matching the version requirement are skipped, and it is
    /// an error if all of them are too new. Versions without a publish time
    /// in the registry index are not affected.
    ///
    /// Disabled by default, since `cargo install` does not honor Cargo's
    /// `min-publish-age` config for the installed crate either. It does not
    /// apply to `--manifest-path` or `--git`.
    ///
    /// It is forwarded to the `cargo install` fallback via `--config`, but
    /// cargo 1.100 ignores it there, so the dependencies built by the
    /// fallback are not filtered.
    #[clap(
        help_heading = "Options",
        long,
        env = "BINSTALL_MIN_PUBLISH_AGE",
        value_name = "AGE",
        value_parser = binstalk_registry::parse_min_publish_age,
    )]
    pub(crate) min_publish_age: Option<Duration>,

    /// The most extracting a package may write to disk, plus what it keeps
    /// in memory of the package's layout, against decompression bombs.
    ///
    /// A number of bytes, optionally followed by `KiB`, `MiB`, `GiB` or `TiB`
    /// (or `K`, `M`, `G`, `T`), e.g. `4GiB`, or `unlimited`.
    #[clap(
        help_heading = "Overrides",
        long,
        env = "BINSTALL_MAX_UNPACK_SIZE",
        value_name = "SIZE",
        default_value = "2GiB",
        value_parser = parse_unpack_size,
    )]
    pub(crate) max_unpack_size: u64,

    /// This option will be passed through to all `cargo-install` invocations.
    ///
    /// It will require `Cargo.lock` to be up to date.
    ///
    /// Since Rust 1.100, `cargo install` uses the `Cargo.lock` packaged in the crate by default
    /// and this flag no longer changes its dependency resolution.
    #[clap(help_heading = "Options", long)]
    pub(crate) locked: bool,

    /// Activate the specified features when installing from source.
    ///
    /// This mirrors the equivalent argument in `cargo install --features`.
    ///
    /// This only takes effect when falling back to `cargo install`; prebuilt binaries are
    /// unaffected, since they are built ahead of time with a fixed set of features.
    #[clap(
        help_heading = "Options",
        long,
        value_name = "FEATURES",
        num_args = 1..,
        action = clap::ArgAction::Append
    )]
    pub(crate) features: Option<Vec<CompactString>>,

    /// Do not activate the `default` feature when installing from source.
    ///
    /// This mirrors the equivalent argument in `cargo install --no-default-features`.
    ///
    /// Like `--features`, this only takes effect when falling back to `cargo install`;
    /// prebuilt binaries are unaffected.
    #[clap(help_heading = "Options", long)]
    pub(crate) no_default_features: bool,

    /// Activate all available features when installing from source.
    ///
    /// This mirrors the equivalent argument in `cargo install --all-features`.
    ///
    /// Like `--features`, this only takes effect when falling back to `cargo install`;
    /// prebuilt binaries are unaffected.
    #[clap(help_heading = "Options", long)]
    pub(crate) all_features: bool,

    /// Deprecated, here for back-compat only. Secure is now on by default.
    #[clap(hide(true), long)]
    pub(crate) secure: bool,

    /// Force a crate to be installed even if it is already installed.
    #[clap(help_heading = "Options", long)]
    pub(crate) force: bool,

    /// Require a minimum TLS version from remote endpoints.
    ///
    /// Defaults to Cargo's `http.ssl-version` (or the `CARGO_HTTP_SSL_VERSION` environment
    /// variable), then 1.2. The highest version available to both this client and the remote
    /// server is negotiated.
    #[clap(help_heading = "Options", long, value_enum, value_name = "VERSION")]
    pub(crate) min_tls_version: Option<TLSVersion>,

    /// Allow plaintext HTTP requests to remote endpoints.
    ///
    /// The default is to only allow HTTPS, rejecting any plaintext HTTP url. This option relaxes
    /// that so registries, git repositories and download urls served over plain HTTP can be used,
    /// which is handy for talking to a local registry during testing.
    ///
    /// Note that this is insecure and not recommended outside of testing.
    #[clap(help_heading = "Options", long)]
    pub(crate) allow_insecure_http: bool,

    /// Select the DNS resolver used for all network requests.
    ///
    /// `hickory` uses the built-in hickory-dns resolver, which reads the system nameservers itself
    /// and falls back to public DNS. It also validates each name with DNSSEC in the
    /// background, without delaying the lookup, and may warn about answers that fail validation;
    /// validation is skipped when the nameservers serve no DNSSEC records or it times out. It
    /// does not protect against forged answers (HTTPS certificate checks do). `system` uses the
    /// operating system's resolver (`getaddrinfo`, or `GetAddrInfoExW` on Windows)
    /// instead, which helps on hosts where hickory-dns cannot resolve names, for example behind
    /// some VPNs or in containers that rely on NSS. The value can also be set with the
    /// `BINSTALL_DNS` environment variable.
    ///
    /// `hickory` is only available when cargo-binstall was built with the `trust-dns` feature
    /// (enabled by default on Linux release binaries); without it
    /// `system` is the only resolver.
    #[clap(
        help_heading = "Options",
        long,
        value_enum,
        env = "BINSTALL_DNS",
        value_name = "RESOLVER",
        default_value_t
    )]
    pub(crate) dns: DnsResolver,

    /// Specify the root certificates to use for https connections,
    /// in addition to default system-wide ones and Cargo's `http.cainfo`
    /// (or the `CARGO_HTTP_CAINFO` environment variable).
    #[clap(
        help_heading = "Options",
        long,
        env = "BINSTALL_HTTPS_ROOT_CERTS",
        value_name = "PATH"
    )]
    pub(crate) root_certificates: Vec<PathBuf>,

    /// Send requests for urls under `FROM` to `TO` instead, e.g. a mirror or
    /// an Artifactory remote repository in a network that cannot reach
    /// GitHub. Can be given multiple times.
    ///
    /// For example `--mirror https://github.com/=https://artifactory.example.com/artifactory/github/`
    /// downloads `https://github.com/o/r/releases/download/v1/a.tgz` from
    /// `https://artifactory.example.com/artifactory/github/o/r/releases/download/v1/a.tgz`.
    /// QuickInstall also needs `https://raw.githubusercontent.com/`.
    ///
    /// `FROM` matches whole path segments, and the mirror with the longest
    /// `FROM` wins. The mirror must follow the redirects of the host it
    /// mirrors, e.g. of a renamed repository, and serve the content itself
    /// rather than redirect to that host.
    ///
    /// Tokens for `FROM`, such as the GitHub token, are not sent to the mirror,
    /// and the GitHub API is not used for packages behind one; credentials in
    /// `TO` (`https://user:password@host/`) are sent to it as basic auth instead.
    /// Without them, the token of a cargo registry on the same host is sent,
    /// though external credential providers are not asked for it, or else the
    /// login and password of the host in netrc (`$NETRC` or `~/.netrc`) as basic
    /// auth. A 401 from the mirror is an error, rather than a missing package.
    ///
    /// Only requests binstall makes itself are mirrored, not those of `git` for
    /// a git registry nor those of `cargo install` when falling back to it.
    ///
    /// `BINSTALL_MIRRORS` takes space separated mirrors. They can also be set in
    /// binstall.toml, as a `[mirrors]` table of `"FROM" = "TO"`, which mirrors
    /// given here replace.
    #[clap(
        help_heading = "Options",
        long = "mirror",
        env = "BINSTALL_MIRRORS",
        // Otherwise `--help` prints the credentials in `TO`.
        hide_env_values = true,
        value_name = "FROM=TO",
        value_delimiter = ' ',
        // Parsed by `settings::load`: clap's error would print the value, and
        // `TO` may hold credentials.
        value_parser = secret_string
    )]
    pub(crate) mirrors: Vec<SecretString>,

    /// Print logs in json format to be parsable.
    #[clap(help_heading = "Options", long)]
    pub json_output: bool,

    /// Provide the github token for accessing the restful API of api.github.com
    ///
    /// Fallback to environment variable `GITHUB_TOKEN` if this option is not
    /// specified (which is also shown by clap's auto generated doc below), or
    /// try environment variable `GH_TOKEN`, which is also used by `gh` cli, if
    /// that is not specified or is empty.
    ///
    /// If none of them are present, then binstall will try to get a github
    /// token from `$HOME/.git-credentials`, `$XDG_CONFIG_HOME/git/credentials`,
    /// `gh auth token` or `git credential fill`, unless
    /// `--no-discover-github-token` is specified.
    #[clap(
        help_heading = "Options",
        long,
        env = "GITHUB_TOKEN",
        // Otherwise `--help` prints the token.
        hide_env_values = true,
        value_name = "TOKEN"
    )]
    pub(crate) github_token: Option<GithubToken>,

    /// Only install packages that are signed
    ///
    /// The default is to verify signatures if they are available, but to allow
    /// unsigned packages as well, except from QuickInstall, whose packages must
    /// be signed and attested.
    ///
    /// Packages of crates without signing information are accepted if they
    /// were downloaded from a GitHub release and have a valid GitHub artifact
    /// attestation from the repository.
    #[clap(help_heading = "Options", long)]
    pub(crate) only_signed: bool,

    /// Don't check any signatures
    ///
    /// The default is to verify signatures if they are available. This option
    /// disables that behaviour entirely, which will also stop downloading
    /// signature files in the first place.
    ///
    /// Note that this is insecure and not recommended outside of testing.
    #[clap(help_heading = "Options", long, conflicts_with = "only_signed")]
    pub(crate) skip_signatures: bool,

    /// Custom settings file
    ///
    /// The default is to read a binstall.toml file from CARGO_HOME or the cargo root directory.
    ///
    /// If a file is not found at the path provided, one will be created with the defaults.
    #[clap(help_heading = "Options", long)]
    pub(crate) settings: Option<PathBuf>,

    /// Print version information
    #[clap(help_heading = "Meta", short = 'V')]
    pub version: bool,

    /// Utility log level
    ///
    /// Set to `trace` to print very low priority, often extremely
    /// verbose information.
    ///
    /// Set to `debug` when submitting a bug report.
    ///
    /// Set to `info` to only print useful information.
    ///
    /// Set to `warn` to only print on hazardous situations.
    ///
    /// Set to `error` to only print serious errors.
    ///
    /// Set to `off` to disable logging completely, this will also
    /// disable output from `cargo-install`.
    ///
    /// If `--log-level` is not specified on cmdline, then cargo-binstall
    /// will try to read environment variable `BINSTALL_LOG_LEVEL` and
    /// interpret it as a log-level.
    #[clap(help_heading = "Meta", long, value_name = "LEVEL")]
    pub log_level: Option<LevelFilter>,

    /// Implies `--log-level debug` and it can also be used with `--version`
    /// to print out verbose information,
    #[clap(help_heading = "Meta", short, long)]
    pub verbose: bool,

    /// Equivalent to setting `log_level` to `off`.
    ///
    /// This would override the `log_level`.
    #[clap(help_heading = "Meta", short, long, conflicts_with("verbose"))]
    pub(crate) quiet: bool,

    #[clap(long, hide(true))]
    pub(crate) self_install: bool,

    /// List installed crates and their installation methods (binstall, cargo install, local path, drifted).
    #[clap(
        help_heading = "Package selection",
        long = "list",
        conflicts_with_all = ["crate_names", "prune"]
    )]
    pub(crate) list: bool,

    /// Prune stale or drifted binstall records for uninstalled or recompiled packages.
    #[clap(
        help_heading = "Package selection",
        long = "prune",
        conflicts_with_all = ["crate_names", "list"]
    )]
    pub(crate) prune: bool,

    /// Print shell completions for the given shell to stdout and exit.
    #[clap(
        help_heading = "Meta",
        long = "completions",
        value_name = "SHELL",
        conflicts_with_all = ["crate_names", "list", "prune"]
    )]
    pub(crate) completions: Option<Shell>,

    #[cfg(feature = "clap-markdown")]
    #[clap(long, hide = true)]
    pub(crate) markdown_help: bool,
}

/// Parse `--max-unpack-size`: bytes with an optional binary unit, or
/// `unlimited`.
fn parse_unpack_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("unlimited") {
        return Ok(u64::MAX);
    }

    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let shift = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kib" => 10,
        "m" | "mib" => 20,
        "g" | "gib" => 30,
        "t" | "tib" => 40,
        unit => {
            return Err(format!(
                "unknown unit `{unit}`, expected KiB, MiB, GiB or TiB"
            ));
        }
    };
    let num: u64 = num
        .parse()
        .map_err(|_| format!("`{s}` is not a size, such as `512MiB`"))?;

    num.checked_mul(1 << shift)
        .ok_or_else(|| format!("`{s}` is too large"))
}

/// `Debug` does not print the token: `Zeroizing`'s does not since 1.9.1.
#[derive(Debug, Clone)]
pub(crate) struct GithubToken(pub(crate) Zeroizing<Box<str>>);

impl From<&str> for GithubToken {
    fn from(s: &str) -> Self {
        Self(Zeroizing::new(s.into()))
    }
}

#[derive(Debug, Copy, Clone, ValueEnum)]
pub(crate) enum TLSVersion {
    #[clap(name = "1.2")]
    Tls1_2,
    #[clap(name = "1.3")]
    Tls1_3,
}

impl From<TLSVersion> for remote::TLSVersion {
    fn from(ver: TLSVersion) -> Self {
        match ver {
            TLSVersion::Tls1_2 => remote::TLSVersion::TLS_1_2,
            TLSVersion::Tls1_3 => remote::TLSVersion::TLS_1_3,
        }
    }
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, ValueEnum)]
pub(crate) enum DnsResolver {
    #[cfg_attr(not(feature = "trust-dns"), default)]
    System,
    #[cfg(feature = "trust-dns")]
    #[default]
    Hickory,
}

impl From<DnsResolver> for remote::DnsResolver {
    fn from(dns: DnsResolver) -> Self {
        match dns {
            DnsResolver::System => remote::DnsResolver::System,
            #[cfg(feature = "trust-dns")]
            DnsResolver::Hickory => remote::DnsResolver::Hickory,
        }
    }
}

/// An alias for a binary, given on the command line as `BIN:ALIAS`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BinAlias {
    pub(crate) bin: CompactString,
    pub(crate) alias: CompactString,
}

impl FromStr for BinAlias {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once(':') {
            Some((bin, alias)) if !bin.is_empty() && !alias.is_empty() => Ok(Self {
                bin: bin.into(),
                alias: alias.into(),
            }),
            _ => Err("expected `BIN:ALIAS`"),
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct RateLimit {
    pub(crate) duration: NonZeroU16,
    pub(crate) request_count: NonZeroU64,
}

impl fmt::Display for RateLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.duration, self.request_count)
    }
}

impl FromStr for RateLimit {
    type Err = ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(if let Some((first, second)) = s.split_once('/') {
            Self {
                duration: first.parse()?,
                request_count: second.parse()?,
            }
        } else {
            Self {
                duration: s.parse()?,
                ..Default::default()
            }
        })
    }
}

impl Default for RateLimit {
    fn default() -> Self {
        Self {
            duration: NonZeroU16::new(10).unwrap(),
            request_count: NonZeroU64::new(1).unwrap(),
        }
    }
}

fn secret_string(value: &str) -> Result<SecretString, Infallible> {
    Ok(SecretString::from_string(value.to_owned()))
}

/// Strategy for installing the package
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct StrategyWrapped(pub(crate) Strategy);

impl StrategyWrapped {
    const VARIANTS: &'static [Self; 3] = &[
        Self(Strategy::CrateMetaData),
        Self(Strategy::QuickInstall),
        Self(Strategy::Compile),
    ];
}

impl ValueEnum for StrategyWrapped {
    fn value_variants<'a>() -> &'a [Self] {
        Self::VARIANTS
    }
    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(self.0.to_str()))
    }
}

pub fn parse() -> (Args, PkgOverride) {
    // Filter extraneous arg when invoked by cargo
    // `cargo run -- --help` gives ["target/debug/cargo-binstall", "--help"]
    // `cargo binstall --help` gives ["/home/ryan/.cargo/bin/cargo-binstall", "binstall", "--help"]
    let mut args: Vec<OsString> = env::args_os().collect();
    let args = if args.get(1).map(|arg| arg == "binstall").unwrap_or_default() {
        // Equivalent to
        //
        //     args.remove(1);
        //
        // But is O(1)
        args.swap(0, 1);
        let mut args = args.into_iter();
        drop(args.next().unwrap());

        args
    } else {
        args.into_iter()
    };

    // Load options
    let mut opts = Args::parse_from(args);

    #[cfg(feature = "clap-markdown")]
    if opts.markdown_help {
        clap_markdown::print_help_markdown::<Args>();
        std::process::exit(0);
    }

    if let Some(shell) = opts.completions {
        clap_complete::generate(
            shell,
            &mut Args::command(),
            "cargo-binstall",
            &mut std::io::stdout(),
        );
        std::process::exit(0);
    }

    if opts.self_install {
        return (opts, Default::default());
    }

    if opts.log_level.is_none() {
        if let Some(log) = env::var("BINSTALL_LOG_LEVEL")
            .ok()
            .and_then(|s| s.parse().ok())
        {
            opts.log_level = Some(log);
        } else if opts.quiet {
            opts.log_level = Some(LevelFilter::Off);
        } else if opts.verbose {
            opts.log_level = Some(LevelFilter::Debug);
        }
    }

    // Ensure no conflict
    let mut command = Args::command();

    if opts.crate_names.len() > 1 {
        let option = if opts.version_req.is_some() {
            "version"
        } else if opts.manifest_path.is_some() {
            "manifest-path"
        } else if !opts.aliases.is_empty() {
            "aliases"
        } else {
            // `opts.git` only exists with the `git` feature, so `cfg!` can't be used here.
            cfg_select! {
                feature = "git" => if opts.git.is_some() { "git" } else { "" },
                _ => "",
            }
        };

        if !option.is_empty() {
            command
                .error(
                    ErrorKind::ArgumentConflict,
                    format_args!(
                        r#"override option used with multi package syntax.
You cannot use --{option} and specify multiple packages at the same time. Do one or the other."#
                    ),
                )
                .exit();
        }

        let feature_option = if opts
            .features
            .as_ref()
            .is_some_and(|features| !features.is_empty())
        {
            "features"
        } else if opts.no_default_features {
            "no-default-features"
        } else if opts.all_features {
            "all-features"
        } else {
            ""
        };

        if !feature_option.is_empty() {
            command
                .error(
                    ErrorKind::ArgumentConflict,
                    format_args!(
                        r#"--{feature_option} option used with multi package syntax.
You cannot use --{feature_option} and specify multiple packages at the same time. Do one or the other."#
                    ),
                )
                .exit();
        }
    }

    // Check strategies for duplicates
    let mut new_dup_strategy_err = || {
        command.error(
            ErrorKind::TooManyValues,
            "--strategies should not contain duplicate strategy",
        )
    };

    if opts.strategies.len() > Strategy::COUNT {
        // If len of strategies is larger than number of variants of Strategy,
        // then there must be duplicates by pigeon hole principle.
        new_dup_strategy_err().exit()
    }

    // Whether specific variant of Strategy is present
    let mut is_variant_present = [false; Strategy::COUNT];

    for strategy in &opts.strategies {
        let index = strategy.0 as u8 as usize;
        if is_variant_present[index] {
            new_dup_strategy_err().exit()
        } else {
            is_variant_present[index] = true;
        }
    }

    let ignore_disabled_strategies = !opts.strategies.is_empty();

    // Default strategies if empty
    if opts.strategies.is_empty() {
        opts.strategies = vec![
            StrategyWrapped(Strategy::CrateMetaData),
            StrategyWrapped(Strategy::QuickInstall),
            StrategyWrapped(Strategy::Compile),
        ];
    }

    // Filter out all disabled strategies
    if !opts.disable_strategies.is_empty() {
        // Since order doesn't matter, we can sort it and remove all duplicates
        // to speedup checking.
        opts.disable_strategies.sort_unstable();
        opts.disable_strategies.dedup();

        // disable_strategies.len() <= Strategy::COUNT, of which is faster
        // to just use [Strategy]::contains rather than
        // [Strategy]::binary_search
        opts.strategies
            .retain(|strategy| !opts.disable_strategies.contains(strategy));

        if opts.strategies.is_empty() {
            command
                .error(ErrorKind::TooFewValues, "You have disabled all strategies")
                .exit()
        }
    }

    // Ensure that Strategy::Compile is specified as the last strategy
    if opts.strategies[..(opts.strategies.len() - 1)].contains(&StrategyWrapped(Strategy::Compile))
    {
        command
            .error(
                ErrorKind::InvalidValue,
                "Compile strategy must be the last one",
            )
            .exit()
    }

    opts.github_token = github_token(opts.github_token.take(), env::var("GH_TOKEN").ok());

    // Not clap's `env`, so an empty or invalid value is ignored instead of
    // failing every run (Cargo rejects it).
    opts.http_timeout = opts
        .http_timeout
        .or_else(|| env::var("CARGO_HTTP_TIMEOUT").ok()?.parse().ok());

    let cli_overrides = PkgOverride {
        pkg_url: opts.pkg_url.take(),
        pkg_fmt: opts.pkg_fmt.take(),
        bin_dir: opts.bin_dir.take(),
        disabled_strategies: Some(
            mem::take(&mut opts.disable_strategies)
                .into_iter()
                .map(|strategy| strategy.0)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
        ignore_disabled_strategies,
        signing: None,
        binary: {
            let mut binary = BTreeMap::<CompactString, BinaryMeta>::new();
            for BinAlias { bin, alias } in mem::take(&mut opts.aliases) {
                binary.entry(bin).or_default().aliases.push(alias);
            }
            binary
        },
    };

    (opts, cli_overrides)
}

/// The first of `--github-token`/`GITHUB_TOKEN` and `GH_TOKEN` that can be a
/// token: a `GITHUB_TOKEN` that is set but empty, as CI often does when the
/// secret is missing, does not hide `GH_TOKEN`.
fn github_token(token: Option<GithubToken>, gh_token: Option<String>) -> Option<GithubToken> {
    token
        .into_iter()
        .chain(gh_token.map(|token| GithubToken(Zeroizing::new(token.into()))))
        .find(|token| token.0.len() >= 10)
}

#[cfg(test)]
mod test {
    use clap::FromArgMatches;
    use strum::VariantArray;

    use super::*;

    #[test]
    fn mirror_value_is_not_printed() {
        let command = Args::command();
        let arg = command
            .get_arguments()
            .find(|arg| arg.get_id() == "mirrors")
            .unwrap();
        assert!(arg.is_hide_env_values_set());
        assert!(
            !format!(
                "{:?}",
                Args::parse_from([
                    "cargo-binstall",
                    "--mirror",
                    "a=https://u:secret-p@m/",
                    "ripgrep"
                ])
            )
            .contains("secret-p")
        );
    }

    #[test]
    fn verify_cli() {
        Args::command().debug_assert()
    }

    #[test]
    fn dry_run_is_refused_where_it_is_not_supported() {
        for flag in ["--prune", "--self-install"] {
            Args::try_parse_from(["cargo-binstall", flag]).unwrap();
            let err = Args::try_parse_from(["cargo-binstall", "--dry-run", flag]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn github_token_is_not_printed() {
        let command = Args::command();
        let arg = command
            .get_arguments()
            .find(|arg| arg.get_id() == "github_token")
            .unwrap();
        assert!(arg.is_hide_env_values_set());

        let token = GithubToken::from("ghp_secret-token");
        assert!(!format!("{token:?}").contains("secret-token"));
    }

    #[test]
    fn test_parse_unpack_size() {
        assert_eq!(parse_unpack_size("0"), Ok(0));
        assert_eq!(parse_unpack_size("1234"), Ok(1234));
        assert_eq!(parse_unpack_size("512MiB"), Ok(512 << 20));
        assert_eq!(parse_unpack_size("2 GiB"), Ok(2 << 30));
        assert_eq!(parse_unpack_size("3g"), Ok(3 << 30));
        assert_eq!(parse_unpack_size("1T"), Ok(1 << 40));
        assert_eq!(parse_unpack_size("Unlimited"), Ok(u64::MAX));

        for bad in ["", "MiB", "1.5GiB", "-1", "1PiB", "99999999999TiB"] {
            assert!(parse_unpack_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn quickinstall_url_matches() {
        let long_help = Args::command()
            .get_opts()
            .find(|opt| opt.get_long() == Some("disable-telemetry"))
            .unwrap()
            .get_long_help()
            .unwrap()
            .to_string();
        assert!(
            long_help.ends_with(binstalk_fetchers::QUICKINSTALL_STATS_URL),
            "{}",
            long_help
        );
    }

    const _: () = assert!(Strategy::VARIANTS.len() == StrategyWrapped::VARIANTS.len());

    #[test]
    fn feature_selection_flags_are_parsed() {
        let args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        assert!(!args.no_default_features);
        assert!(!args.all_features);

        let args = Args::try_parse_from([
            "cargo-binstall",
            "--no-default-features",
            "--all-features",
            "ripgrep",
        ])
        .unwrap();
        assert!(args.no_default_features);
        assert!(args.all_features);
    }

    #[test]
    fn gh_token_is_used_if_github_token_cannot_be_a_token() {
        let token = |token: Option<&str>, gh_token: Option<&str>| {
            github_token(token.map(GithubToken::from), gh_token.map(String::from))
                .map(|token| token.0.to_string())
        };
        let (a, b) = ("ghp_aaaaaaaaaaaa", "ghp_bbbbbbbbbbbb");

        assert_eq!(token(None, None), None);
        assert_eq!(token(Some(a), None).as_deref(), Some(a));
        assert_eq!(token(None, Some(b)).as_deref(), Some(b));
        assert_eq!(token(Some(a), Some(b)).as_deref(), Some(a));

        // Too short to be a token, e.g. `GITHUB_TOKEN=""`
        assert_eq!(token(Some(""), Some(b)).as_deref(), Some(b));
        assert_eq!(token(Some("x"), Some(b)).as_deref(), Some(b));
        assert_eq!(token(Some(""), None), None);
        assert_eq!(token(Some(a), Some("")).as_deref(), Some(a));
        assert_eq!(token(None, Some("")), None);
    }

    #[test]
    fn targets_are_comma_separated() {
        let args = Args::try_parse_from([
            "cargo-binstall",
            "--targets",
            "x86_64-unknown-linux-gnu,x86_64-unknown-linux-musl",
            "--target",
            "aarch64-apple-darwin",
            "ripgrep",
        ])
        .unwrap();
        assert_eq!(
            args.targets.unwrap(),
            [
                "x86_64-unknown-linux-gnu",
                "x86_64-unknown-linux-musl",
                "aarch64-apple-darwin"
            ]
        );
    }

    #[test]
    fn the_last_of_versioned_and_no_versioned_wins() {
        for (args, versioned) in [
            (&["--versioned"][..], true),
            (&["--versioned", "--no-versioned"], false),
            (&["--no-versioned", "--versioned"], true),
            (&["--versioned", "--no-symlinks"], false),
            (&["--no-symlinks", "--versioned"], true),
        ] {
            let args = ["cargo-binstall", "foo"].iter().chain(args);
            assert_eq!(Args::parse_from(args).versioned, versioned);
        }
    }

    #[test]
    fn aliases_are_parsed_as_bin_alias_pairs() {
        let alias = |bin: &str, alias: &str| BinAlias {
            bin: bin.into(),
            alias: alias.into(),
        };

        let args = Args::try_parse_from([
            "cargo-binstall",
            "--aliases",
            "bin-a:a,bin-b:b",
            "--aliases",
            "bin-a:aa",
            "mycrate",
        ])
        .unwrap();
        assert_eq!(
            args.aliases,
            [
                alias("bin-a", "a"),
                alias("bin-b", "b"),
                alias("bin-a", "aa")
            ]
        );

        for bad in ["a", ":a", "bin-a:", ""] {
            assert!(
                Args::try_parse_from(["cargo-binstall", "--aliases", bad, "mycrate"]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[cfg(feature = "trust-dns")]
    #[test]
    fn dns_defaults_to_hickory() {
        let args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        assert_eq!(args.dns, DnsResolver::Hickory);
    }

    #[cfg(not(feature = "trust-dns"))]
    #[test]
    fn dns_defaults_to_system_without_hickory() {
        let args = Args::try_parse_from(["cargo-binstall", "ripgrep"]).unwrap();
        assert_eq!(args.dns, DnsResolver::System);

        assert!(Args::try_parse_from(["cargo-binstall", "--dns", "hickory", "ripgrep"]).is_err());
    }

    #[test]
    fn dns_flag_selects_resolver() {
        let args = Args::try_parse_from(["cargo-binstall", "--dns", "system", "ripgrep"]).unwrap();
        assert_eq!(args.dns, DnsResolver::System);

        #[cfg(feature = "trust-dns")]
        {
            let args =
                Args::try_parse_from(["cargo-binstall", "--dns", "hickory", "ripgrep"]).unwrap();
            assert_eq!(args.dns, DnsResolver::Hickory);
        }

        assert!(
            Args::try_parse_from(["cargo-binstall", "--dns", "getaddrinfo", "ripgrep"]).is_err()
        );
    }

    #[test]
    fn dns_env_var_selects_resolver() {
        let cmd = Args::command();
        let env_name = cmd
            .get_arguments()
            .find(|arg| arg.get_id() == "dns")
            .unwrap()
            .get_env()
            .unwrap();
        assert_eq!(env_name, "BINSTALL_DNS");

        // Parse against a renamed variable so this test cannot race with the
        // other tests in this module that also read the real `BINSTALL_DNS`.
        // clap captures the variable's value when `Arg::env` is called, so set
        // it first.
        // SAFETY: tests are run with cargo-nextest (one process per test), so no other
        // thread reads or writes the environment concurrently.
        unsafe { env::set_var("TEST_BINSTALL_DNS", "system") };
        let cmd = cmd.mut_arg("dns", |arg| arg.env("TEST_BINSTALL_DNS"));
        // SAFETY: tests are run with cargo-nextest (one process per test), so no other
        // thread reads or writes the environment concurrently.
        unsafe { env::remove_var("TEST_BINSTALL_DNS") };

        let parse = |argv: &[&str]| {
            Args::from_arg_matches(&cmd.clone().try_get_matches_from(argv).unwrap()).unwrap()
        };
        let from_env = parse(&["cargo-binstall", "ripgrep"]);
        assert_eq!(from_env.dns, DnsResolver::System);

        #[cfg(feature = "trust-dns")]
        {
            let flag_wins = parse(&["cargo-binstall", "--dns", "hickory", "ripgrep"]);
            assert_eq!(flag_wins.dns, DnsResolver::Hickory);
        }
    }
}
