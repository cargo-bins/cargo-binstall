# Cargo B(inary)Install

<p align="center">
  <img src="https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/assets/cargo-binstall-logo.svg"
       alt="cargo-binstall logo" width="400">
</p>

Binstall provides a low-complexity mechanism for installing Rust binaries as an
alternative to building from source (via `cargo install`) or manually
downloading packages. This is intended to work with existing CI artifacts and
infrastructure, and with minimal overhead for package maintainers.

Binstall works by fetching the crate information from `crates.io` and searching
the linked `repository` for matching releases and artifacts, falling back to the
[quickinstall](https://github.com/alsuren/cargo-quickinstall) third-party
artifact host, to alternate targets as supported, and finally to `cargo install`
as a last resort.

[![CI build](https://github.com/cargo-bins/cargo-binstall/actions/workflows/ci.yml/badge.svg)](https://github.com/cargo-bins/cargo-binstall/actions)
[![GitHub tag](https://img.shields.io/github/tag/cargo-bins/cargo-binstall.svg)](https://github.com/cargo-bins/cargo-binstall/releases)
[![Crates.io](https://img.shields.io/crates/v/cargo-binstall.svg)](https://crates.io/crates/cargo-binstall)

_You may want to
[see this page as it was when the latest version was published](https://crates.io/crates/cargo-binstall)._

## Usage

```console
$ cargo binstall radio-sx128x@0.14.1-alpha.5
cargo-binstall:  INFO resolve: Resolving package: 'radio-sx128x@=0.14.1-alpha.5'
cargo-binstall:  WARN The package radio-sx128x v0.14.1-alpha.5 (x86_64-unknown-linux-gnu) has been downloaded from github.com
cargo-binstall:  INFO This will install the following binaries:
  - sx128x-util => /home/.cargo/bin/sx128x-util
Do you wish to continue? [yes]/no
? yes
cargo-binstall:  INFO Installing binaries...
cargo-binstall:  INFO Done in 2.838798298s
```

Binstall aims to be a drop-in replacement for `cargo install` in many cases, and
supports similar options.

For unattended use (e.g. in CI), use the `--no-confirm` flag. For additional
options please see `cargo binstall --help`.

## For Crate Authors

To support `cargo binstall` for your crate, add metadata to your `Cargo.toml`
and publish pre-built binaries to GitHub Releases on each release.

See
[SUPPORT.md](https://github.com/cargo-bins/cargo-binstall/blob/main/SUPPORT.md)
for full documentation on the metadata format, artifact naming, and supported
options.

## Installation

### If you already have it

To upgrade cargo-binstall, use `cargo binstall cargo-binstall`!

### Quickly

Here are one-liners for downloading and installing a pre-compiled
`cargo-binstall` binary.

#### Linux and macOS

```
curl -L --proto '=https' --tlsv1.2 -sSf https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.sh | bash
```

The script prints each command it runs when `CI` or `BINSTALL_DEBUG` is set, which helps when an install fails.

or if you have [homebrew](https://brew.sh/) installed:

```
brew install cargo-binstall
```

#### Windows

```
Set-ExecutionPolicy Unrestricted -Scope Process; iex (iwr -UseBasicParsing "https://raw.githubusercontent.com/cargo-bins/cargo-binstall/main/install-from-binstall-release.ps1").Content
```

### Manually

Download the relevant package for your system below, unpack it, and move the
`cargo-binstall` executable into `$HOME/.cargo/bin`:

<!-- BEGIN generated:download-table from .github/workflows/release-packages.yml, run `just update-docs` to update -->
| OS      | Arch                      | URL                                                                                                                              |
| ------- | ------------------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| Linux   | x86\_64 (musl)            | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-unknown-linux-musl.tgz               |
| Linux   | x86\_64 (glibc 2.17+)     | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-unknown-linux-gnu.tgz                |
| Linux   | x86\_64 (glibc 2.36+)     | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-unknown-linux-gnu-glibc2.36.tgz      |
| Linux   | armv7 (musl)              | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-armv7-unknown-linux-musleabihf.tgz          |
| Linux   | armv7 (glibc 2.17+)       | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-armv7-unknown-linux-gnueabihf.tgz           |
| Linux   | armv7 (glibc 2.36+)       | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-armv7-unknown-linux-gnueabihf-glibc2.36.tgz |
| Linux   | arm64 (musl)              | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-aarch64-unknown-linux-musl.tgz              |
| Linux   | arm64 (glibc 2.17+)       | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-aarch64-unknown-linux-gnu.tgz               |
| Linux   | arm64 (glibc 2.36+)       | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-aarch64-unknown-linux-gnu-glibc2.36.tgz     |
| Linux   | riscv64 (musl)            | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-riscv64gc-unknown-linux-musl.tgz            |
| Mac     | Intel                     | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-apple-darwin.zip                     |
| Mac     | Apple Silicon             | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-aarch64-apple-darwin.zip                    |
| Mac     | Universal<br>(both archs) | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-universal-apple-darwin.zip                  |
| Windows | Intel/AMD                 | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-x86_64-pc-windows-msvc.zip                  |
| Windows | ARM 64                    | https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-aarch64-pc-windows-msvc.zip                 |
<!-- END generated:download-table -->

### From source

With a recent [Rust](https://rustup.rs) installed:

```
cargo install cargo-binstall --locked
```

### In GitHub Actions

We provide a first-party, minimal action that installs Binstall:

```yml
- uses: cargo-bins/cargo-binstall@main
  with:
      version: "1.2.3" # optional, or "latest"; defaults to the action's own version
      verify-attestation: "true" # optional; defaults to "auto"
```

Before running the downloaded Binstall, the action checks it with [`gh attestation verify`](https://cli.github.com/manual/gh_attestation_verify) against the provenance attested by Binstall's release workflow, so a tampered release asset is caught without trusting Binstall to check itself.
With the default `auto`, the check is skipped with a warning when `gh` isn't installed (it is on GitHub-hosted runners), the job runs on GitHub Enterprise Server or GHE.com (its token is not for github.com), or the version predates attestations (before 1.19.0); `true` fails instead, and `false` turns the check off.
Only `gh` gets the job's token, not the installed Binstall.
Set `GITHUB_TOKEN: ${{ github.token }}` in the `env` of the steps that run it, as runners share the few requests GitHub's API allows without a token.

For more features, we recommend the excellent
[taiki-e/install-action](https://github.com/marketplace/actions/install-development-tools),
which has dedicated support for selected tools and uses Binstall for everything
else.

## Companion tools

These are useful _third-party_ tools which work well with Binstall.

### [`cargo-update`](https://github.com/nabijaczleweli/cargo-update)

While you can upgrade crates explicitly by running `cargo binstall` again,
`cargo-update` takes care of updating all tools as needed. It automatically uses
Binstall to install the updates if it is present.

### [`cargo-run-bin`](https://github.com/dustinblackman/cargo-run-bin)

Binstall and `cargo install` both install tools globally by default, which is
fine for system-wide tools. When installing tooling for a project, however, you
may prefer to both scope the tools to that project and control their versions in
code. That's where `cargo-run-bin` comes in, with a dedicated section in your
Cargo.toml and a short cargo subcommand. When Binstall is available, it installs
from binary whenever possible... and you can even manage Binstall itself with
`cargo-run-bin`!

## Unsupported crates

Binstall is generally smart enough to auto-detect artifacts in most situations.
However, if a package fails to install, you can manually specify the `pkg-url`,
`bin-dir`, and `pkg-fmt` as needed at the command line, with values as
documented in
[SUPPORT.md](https://github.com/cargo-bins/cargo-binstall/blob/main/SUPPORT.md).

```console
$ cargo-binstall \
  --pkg-url="{ repo }/releases/download/{ version }/{ name }-{ version }-{ target }.{ archive-format }" \
  --pkg-fmt="txz" \
  crate_name
```

A project that is not on crates.io, or not written in Rust, can be installed too,
from a `Cargo.toml` you write for it, see
[Installing a project that is not on crates.io](https://github.com/cargo-bins/cargo-binstall/blob/main/SUPPORT.md#installing-a-project-that-is-not-on-cratesio).

Maintainers wanting to make their users' life easier can add
[explicit Binstall metadata](https://github.com/cargo-bins/cargo-binstall/blob/main/SUPPORT.md)
to `Cargo.toml` to locate the appropriate binary package for a given version and
target.

## Signatures

We have initial, limited
[support](https://github.com/cargo-bins/cargo-binstall/blob/main/SIGNING.md) for
maintainers to specify a signing public key and where to find package
signatures. With this enabled, Binstall will download and verify signatures for
that package.

QuickInstall signs and attests all of its packages, so Binstall refuses one
without a valid signature and [GitHub attestation](https://github.com/cargo-bins/cargo-binstall/blob/main/SIGNING.md#github-artifact-attestations).
Looking up the attestation takes a request to GitHub's API, which allows 60 an
hour without a token (`GITHUB_TOKEN`). If it can't be looked up, the package is
refused too, and the crate is usually built from source.

You can use `--only-signed` to refuse to install packages if they're not signed.

If you like to live dangerously (please don't use this outside testing), you can
use `--skip-signatures` to disable checking or even downloading signatures at
all.

## FAQ

### Why use this?

Because `wget`-ing releases is frustrating, `cargo install` takes a not
inconsequential portion of forever on constrained devices, and often putting
together actual _packages_ is overkill.

### Why use the cargo manifest?

Crates already have these, and they already contain a significant portion of the
required information. Also, there's this great and woefully underused (IMO)
`[package.metadata]` field.

### Is this secure?

Yes and also no?

We have
[initial support](https://github.com/cargo-bins/cargo-binstall/blob/main/SIGNING.md)
for verifying signatures, but not a lot of the ecosystem produces signatures at
the moment. See [#1](https://github.com/cargo-bins/cargo-binstall/issues/1) to
discuss more on this.

We always pull the metadata from crates.io over HTTPS, and verify the checksum
of the crate tar. We also enforce using HTTPS with TLS >= 1.2 for the actual
download of the package files.

Compared to something like a `curl ... | sh` script, we're not running arbitrary
code, but of course the crate you're downloading a package for might itself be
malicious!

### Does it work behind a proxy?

Yes, the proxy is read from the `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY`
environment variables (or their lowercase forms), with hosts to reach directly
in `NO_PROXY`. A proxy that needs a login takes it in the URL, like
`HTTPS_PROXY=http://user:password@proxy.example.com:8080`, with special
characters in the user or password percent-encoded. `socks5://` and
`socks5h://` proxies work too. On macOS and Windows, the system proxy settings
are used when none of these are set.

As with Cargo, Cargo's `http.proxy` setting (or the `CARGO_HTTP_PROXY`
environment variable) takes precedence over all of these, and is used for every
request except to hosts in `NO_PROXY`. It takes libcurl's format, like
`proxy.example.com:8080` or `http://user:password@proxy.example.com:8080`.
Cargo also reads `http.proxy` from your git configuration, which binstall does
not.

If the proxy or network re-signs HTTPS traffic with its own certificate
authority, pass its certificate with `--root-certificates` (or
`BINSTALL_HTTPS_ROOT_CERTS`), or set Cargo's `http.cainfo` (or
`CARGO_HTTP_CAINFO`) to it.

To install from a private registry instead of crates.io, pass `--registry` or
`--index`, as with `cargo install`.

### Can I use it without access to GitHub?

Yes, with a mirror of it, such as an Artifactory remote repository:
`--mirror FROM=TO` sends the requests for urls under `FROM` to `TO` instead.

```sh
cargo binstall \
  --mirror https://github.com/=https://artifactory.example.com/artifactory/github/ \
  ripgrep
```

`BINSTALL_MIRRORS` takes space separated mirrors, and binstall.toml (in
`$CARGO_HOME`) a `[mirrors]` table:

```toml
[mirrors]
"https://github.com/" = "https://user:token@artifactory.example.com/artifactory/github/"
```

Tokens for GitHub are not sent to a mirror, and its API is not used for
packages behind one: credentials in the mirror's url, percent-encoded, are sent
to it instead. A mirror whose url has none gets them from where they already
are, so they need not be written into binstall.toml:

- the token of a cargo registry on the same host (scheme, host and port), found
  as cargo finds it (`CARGO_REGISTRIES_<NAME>_TOKEN`, `credentials.toml`,
  `config.toml` or `cargo:token-from-stdout`), e.g. when Artifactory serves both
  the registry and the mirror; the `--registry` or default one first, if several
  share it;
- otherwise the `machine` of the mirror's host in `$NETRC`, or else `~/.netrc`
  (`~/_netrc` on Windows), as basic auth.

The mirror must follow the redirects of the host it mirrors, e.g. of a renamed
repository, and serve the content itself rather than redirect to that host. A
mirror's 404 for a release's asset list, on GitHub or
another forge, is not taken to mean that the release is missing, since the
mirror may not serve it, so more possible package names may be tried. Any other
host works the same way, e.g.
`https://raw.githubusercontent.com/` for QuickInstall, and crates.io itself can
be replaced with `--registry`.
The [Sigstore trusted roots](./SIGNING.md#sigstore) are updated from
`https://tuf-repo-cdn.sigstore.dev/` and `https://tuf-repo.github.com/`, which
can have a mirror too. If the update fails, the roots built into binstall are
used.

### What if a server stops answering?

As with Cargo, a request is given up on when connecting, or waiting for more of
the response, takes longer than the timeout. It is read from `--http-timeout`
(or `CARGO_HTTP_TIMEOUT`), then Cargo's `http.timeout`, then `HTTP_TIMEOUT`, in
seconds, and is 30 seconds by default. `0` turns it off. A request that timed
out is retried twice, or as often as Cargo's `net.retry` (or `CARGO_NET_RETRY`)
says, and a download is continued from where it stopped. This also applies
to git, for a git index or `--git`, except that a download is not continued.

### What do the error codes mean?

You can find a full description of errors including exit codes here:
<https://docs.rs/binstalk/latest/binstalk/errors/enum.Exit.html>

### Are debug symbols available?

Yes! Extra pre-built packages with a `.full` suffix are available and contain
debug symbols (line tables), documentation files, and extra binaries like the
`detect-wasi` and `detect-targets` utilities. The binaries in them are the same
stripped ones as in the plain packages, with the debug symbols next to them:

- Linux: `<binary>.debug`, found by gdb and lldb through the binary's
  `.gnu_debuglink` when it sits in the same directory.
- macOS: `<binary>.dSYM` bundles.
- Windows: `<binary>.pdb` files (with underscores, like `cargo_binstall.pdb`).

## Telemetry collection

Some crate installation strategies may collect anonymized usage statistics by
default. Currently, only the name of the crate to be installed, its version, the
target platform triple, and the collecting user agent are sent to endpoints
under the `https://cargo-quickinstall-stats-server.fly.dev/record-install` URL
when the `quickinstall` artifact host is used. The maintainers of the
`quickinstall` project use this data to determine which crate versions are most
worthwhile to build and host. The aggregated collected telemetry is publicly
accessible at
<https://alsuren.grafana.net/public-dashboards/12d4ec3edf2548a1850a813e00592b53>.
Should you be interested in it, the backend code for these endpoints can be
found at
<https://github.com/cargo-bins/cargo-quickinstall/tree/main/stats-server>.

If you prefer not to participate in this data collection, you can opt out by any
of the following methods:

- Setting the `--disable-telemetry` flag in the command line interface.
- Setting the `BINSTALL_DISABLE_TELEMETRY` environment variable to `true`.
- Disabling the `quickinstall` strategy with
  `--disable-strategies quick-install`, or if specifying a list of strategies to
  use with `--strategies`, avoiding including `quick-install` in that list.
- Adding `quick-install` to the `disabled-strategies` configuration key in the
  crate metadata (refer to
  [the related support documentation](SUPPORT.md#support-for-cargo-binstall) for
  more details).

---

If you have ideas/contributions or anything is not working the way you expect
(in which case, please include an output with `--log-level debug`) and feel free
to open an issue or PR.
