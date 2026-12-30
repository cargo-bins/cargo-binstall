# Signature support

Binstall supports verifying signatures of downloaded files, made with [minisign](#minisign), [OpenPGP (GnuPG)](#openpgp-gnupg) or [SSH keys](#ssh), keyless with [Sigstore](#sigstore), and [GitHub artifact attestations](#github-artifact-attestations) of GitHub release assets.

This feature requires adding to the Cargo.toml metadata: no autodiscovery here!

## Minimal example

Generate a [minisign](https://jedisct1.github.io/minisign/) keypair:

```console
# -E picks Ed25519 on minisign 2.0+ / rsign2 0.7+ (see Post-quantum below);
# older versions only make Ed25519 keys and don't know -E, so drop it there.
minisign -G -E -W -p signing.pub -s signing.key

# or with rsign2:
rsign generate -E -W -p signing.pub -s signing.key
```

In your Cargo.toml, put:

```toml
[package.metadata.binstall.signing]
algorithm = "minisign"
pubkey = "RWRnmBcLmQbXVcEPWo2OOKMI36kki4GiI7gcBgIaPLwvxe14Wtxm9acX"
```

Replace the value of `pubkey` with the public key in your `signing.pub`.

Save the `signing.key` as a secret in your CI, then use it when building packages:

```console
tar cvf package-name.tar.zst your-files # or however

minisign -S -W -s signing.key -x package-name.tar.zst.sig -m package-name.tar.zst

# or with rsign2:
rsign sign -W -s signing.key -x package-name.tar.zst.sig package-name.tar.zst
```

Upload both your package and the matching `.sig`.

Now when binstall downloads your packages, it will also download the `.sig` file and use the `pubkey` in the Cargo.toml to verify the signature.
If the signature has a trusted comment, it will print it at install time.

By default, `minisign` and `rsign2` prompt for a password; above we disable this with `-W`.
While you _can_ set a password, we recommend instead using [age](https://github.com/FiloSottile/age) (or the Rust version [rage](https://github.com/str4d/rage)) to separately encrypt the key, which we find is much better for automation.

```console
rage-keygen -o age.key
Public key: age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p

rage -r age1ql3z7hjy54pw3hyww5ayyfg7zqgvc7w3j2elw8zmrj2kg5sfn9aqmcac8p -o signing.key.age signing.key
rage -d -i age.key -o signing.key signing.key.age
```

For just-in-time or "keyless" schemes, securely generating and passing the ephemeral key to other jobs or workflows presents subtle issues.
`cargo-binstall` has an implementation in [its own release process][`release-cli.yml`] that you can use as example.

[`expect`]: https://linux.die.net/man/1/expect
[`release-cli.yml`]: https://github.com/cargo-bins/cargo-binstall/blob/main/.github/workflows/release-cli.yml

## Reference

- `algorithm`: required, see below.
  Binstall 1.29 and older can't read the `[package.metadata.binstall]` of a crate using an algorithm added later (anything but `"minisign"`) and fail to install it.
  Binstall 1.30 and newer skip the signature of an algorithm they don't know, or refuse the package with `--only-signed`.
  A misspelled algorithm is unknown too, so after adding the section, install the package once with `--only-signed` to check that the signature is verified.
- `pubkey`: required, must be the public key.
- `file`: optional, a template to specify the URL of the signature file. Defaults to `{ url }.sig` where `{ url }` is the download URL of the package. A suffix like `.sig` goes before the URL's query and fragment: the signature of `a.tgz?raw=true` is `a.tgz.sig?raw=true`.

### Minisign

`algorithm` must be `"minisign"`.

The legacy signature format is not supported.

A trusted comment with a tab-separated `file:NAME` field, as `minisign` and `rsign` write by default, must name the package's file: sign it under the name it is published with.
The name is looked for in the last two parts of the download URL's path; if it isn't there (`/get?file=NAME`), sign with a comment of your own (`-t`).
Without this field, a valid signature of another version's or target's package is accepted too, and with it, one of a package with the same file name.

The `pubkey` must be in the same format as minisign generates.
It may or may not include the untrusted comment; it's ignored by Binstall so we recommend not.

#### Post-quantum (Minisign 2) keys

Minisign 2 adds post-quantum SLH-DSA keys, and minisign 2.0 (`minisign -G`) and rsign2 0.7 (`rsign generate`) create them by default.
Binstall verifies them since v1.30.0, but v1.29.0 and older reject them, so their users fall back to other strategies.
The examples above pass `-E` to create an Ed25519 key instead; drop it once your users run v1.30.0 or newer.

SLH-DSA signatures are about 10 KB instead of about 300 bytes, and Minisign 2 tools write them to `.minisig2` by default.
Either pass `-x package-name.tar.zst.sig` when signing, or tell binstall where to look:

```toml
[package.metadata.binstall.signing]
algorithm = "minisign"
pubkey = "..."
file = "{ url }.minisig2"
```

To serve both older and newer binstall, sign each package with both an Ed25519 and an SLH-DSA key,
upload both signatures, and put the SLH-DSA key behind [`binstall_version_at_least`](./SUPPORT.md#using-features-of-newer-cargo-binstall-versions).
v1.30.0 and newer only download and check the `.minisig2`; v1.29.0 and older keep using the `.sig`:

```console
rsign sign -W -s ed25519.key -x package-name.tar.zst.sig package-name.tar.zst
rsign sign -W -s slh-dsa.key -x package-name.tar.zst.minisig2 package-name.tar.zst
```

```toml
[package.metadata.binstall.signing]
algorithm = "minisign"
pubkey = "RW..." # Ed25519

[package.metadata.binstall.overrides.'cfg(binstall_version_at_least = "1.30")'.signing]
algorithm = "minisign"
pubkey = "U0..." # SLH-DSA
file = "{ url }.minisig2"
```

An exact-target override, or an earlier matching `cfg` override, that has its own `signing` wins over this one.

Binstall's own releases are signed this way, with two just-in-time keys.

### OpenPGP (GnuPG)

`algorithm` must be `"openpgp"` (or `"gpg"`).

The `pubkey` is the ASCII-armored public key, as `gpg --armor --export` prints it:

```toml
[package.metadata.binstall.signing]
algorithm = "openpgp"
pubkey = """
-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEawVXwhYJKwYBBAHaRw8BAQdAS8/geE9fslMGYfmX3EqOgx7zQeDVhuk59GWW
...
-----END PGP PUBLIC KEY BLOCK-----
"""
```

Sign each package with a detached signature:

```console
gpg --detach-sign package-name.tar.zst
```

This writes the binary `package-name.tar.zst.sig`, the default signature file name; armored signatures (`--armor`, usually named `.asc`, see `file` above) work too.
A signature from any key or subkey in `pubkey` is accepted, and when the signature file holds several signatures (in one armored block, not several `.asc` files concatenated), one valid signature among the first 16 is enough.

Supported are v4 and v6 (RFC 9580) keys using RSA (2048 to 8192 bits), DSA (2048 bits or more), ECDSA over NIST P-256/384/521 or secp256k1, Ed25519 or Ed448, v6 keys using the post-quantum (RFC 9980) ML-DSA-65+Ed25519, ML-DSA-87+Ed448 or SLH-DSA-SHAKE-128s/128f/256s, and signatures over SHA-256 or stronger.
Ed25519, P-256, secp256k1 and RSA or DSA keys under 3072 bits work, but Binstall warns about them: prefer a P-384, P-521, Ed448 or post-quantum key.
(Minisign's Ed25519 keys get no such warning, since Minisign has no stronger classical key.)
Text-mode (`--textmode`), cleartext and inline signatures, and signatures with critical subpackets other than the creation time, expiry and issuer (such as `--sig-notation '!...'` or `--sig-policy-url '!...'`), are not supported.
`pubkey` must be a single armored block, which may hold several certificates (`gpg --armor --export A B`, not two exports concatenated), for example while rotating keys.
Like a minisign or SSH key, the keys in `pubkey` are trusted as they are: Binstall doesn't check their self-signatures or key flags.
To stop trusting a key or subkey, remove it from `pubkey`.
Revoking it in GnuPG only changes your keyring, but a fresh `gpg --armor --export` carries the revocation, and Binstall skips revoked keys and subkeys, so pasting that in works too.
Versions already published keep their old `pubkey`, and still trust the key.
A key or subkey that had expired (as its newest self-signature says) when the signature was made, or when the package was uploaded if that is later, is not accepted, nor is a signature that had expired when the package was uploaded (`gpg --default-sig-expire`), so old releases keep installing after their key expires.
The upload time is the `Last-Modified` date the package's server sends, such as GitHub's for release assets. Without it, the crate version's publish time in the registry index is used instead, but only for signatures made before it; failing that, signature expiry is checked against the current time.
A mirror should keep the original `Last-Modified` (as `wget` and `rsync -t` do), or packages signed by a key that expired since may be refused through it.
On a server that isn't GitHub, signature expiry is only as trustworthy as that server's `Last-Modified`: one that sends an old date makes an expired signature pass.

OpenPGP verification is part of the `openpgp-signing` cargo feature of cargo-binstall, which is on by default.
A build without it treats `algorithm = "openpgp"` as an unsupported algorithm.

### SSH

`algorithm` must be `"ssh"`.

The `pubkey` is the public key line of a `.pub` file (an `authorized_keys` line without options), for example `"ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA... comment"`.
`ssh-ed25519`, `ecdsa-sha2-nistp256`, `ecdsa-sha2-nistp384`, `ecdsa-sha2-nistp521` and `ssh-rsa` (2048 to 8192 bits) keys are supported, and so are post-quantum hybrid `ssh-mldsa44-ed25519` keys.
Ed25519, P-256 and RSA keys under 3072 bits work, but Binstall warns about them: prefer a P-384, P-521 or post-quantum key.
(Minisign's Ed25519 keys get no such warning, since Minisign has no stronger classical key.)
Security keys (`sk-*`) and SSH certificates are not.

OpenSSH 10.6 and newer make `ssh-mldsa44-ed25519` keys with `ssh-keygen -t mldsa44-ed25519`; the experimental ones of OpenSSH 10.4 and 10.5 don't work, so regenerate them.
These keys are big: the `pubkey` line is about 1.9 KB, and each signature about 5.4 KB.

Sign each package with the `file` namespace:

```console
ssh-keygen -Y sign -f signing.key -n file package-name.tar.zst
```

This writes `package-name.tar.zst.sig`, the default signature file name.
Binstall rejects signatures made for any other namespace, so that a signature made for something else, like a git commit, can't pass as a package signature.
At install time, it prints the SHA256 fingerprint of the key, the same as `ssh-keygen -l` prints.

SSH verification is part of the `ssh-signing` cargo feature of cargo-binstall, which is on by default.
A build without it treats `algorithm = "ssh"` as an unsupported algorithm.

### Sigstore

`algorithm` must be `"sigstore"`; `pubkey` is not used, `identity` and `issuer` are required.

Sigstore signs with a short-lived certificate issued to an OIDC identity, such as a CI workflow or an email address, so there is no key to keep.
Sign each package with [cosign](https://github.com/sigstore/cosign), which writes a bundle with the signature, the certificate and the transparency log entry:

```console
cosign sign-blob --new-bundle-format --bundle package-name.tar.zst.sigstore.json package-name.tar.zst
```

`package-name.tar.zst.sigstore.json` is the default signature file name for this algorithm.
DSSE bundles of [SLSA provenance](https://slsa.dev/provenance/v1), as made by `actions/attest-build-provenance` or `cosign attest-blob --new-bundle-format --type slsaprovenance1`, work too; other attestations, such as SBOMs, are refused, as `gh attestation verify` does by default. If provenance names the file, it must be the package's, compared as for [Minisign](#minisign); a signature by `cosign sign-blob` can't name it.

```toml
[package.metadata.binstall.signing]
algorithm = "sigstore"
# The certificate's identity (its subject alternative name). This is a
# template, with the same variables as `pkg-url`.
identity = "https://github.com/owner/repo/.github/workflows/release.yml@refs/tags/v{ version }"
# The OIDC issuer of the certificate.
issuer = "https://token.actions.githubusercontent.com"
```

Both must match exactly: for a CI workflow, the identity usually ends with the git ref the workflow ran on, hence the template.
Some common issuers are `https://token.actions.githubusercontent.com` (GitHub Actions), `https://gitlab.com` (GitLab CI), `https://accounts.google.com` and `https://github.com/login/oauth` (people signing with their account).

Bundles are verified against the trusted root of the Sigstore public-good instance or of GitHub's, which Binstall keeps up to date with [TUF](https://theupdateframework.io/), as `cosign` and `gh attestation verify` do.
The root is cached in `~/.cache/cargo-binstall/sigstore-tuf` (or `$XDG_CACHE_HOME/cargo-binstall/sigstore-tuf`; `~/Library/Caches/cargo-binstall/sigstore-tuf` on macOS, `%LOCALAPPDATA%\cargo-binstall\cache\sigstore-tuf` on Windows), and is updated from `tuf-repo-cdn.sigstore.dev` or `tuf-repo.github.com` only once its metadata expires, about once a week: five requests per root the first time, usually two or three after that.
Before updating, Binstall also looks in the caches of `cosign` (`$TUF_ROOT` or `~/.sigstore/root`, public-good instance only) and `gh attestation verify` (`.sigstore/root` in `gh`'s cache directory), which are verified the same way and kept in Binstall's cache when up to date: then no request is made at all. Neither tool keeps old roots, so their cache may not be usable once its root is more than one version ahead of Binstall's.
Unlike those tools, if updating fails or takes over 10 seconds (on every run, until the update succeeds), Binstall warns and uses the root built into it, which goes stale: Sigstore adds transparency log shards and GitHub rotates its certificate authority about every six months, so a bundle made with a newer shard or authority fails to verify until Binstall is updated.

Sigstore verification is part of the `sigstore-signing` cargo feature of cargo-binstall, which is on by default.
A build without it treats `algorithm = "sigstore"` as an unsupported algorithm.

### GitHub artifact attestations

`algorithm` must be `"github-attestations"`; `pubkey` and `file` are not used.

```toml
[package.metadata.binstall.signing]
algorithm = "github-attestations"
```

Only packages downloaded from a GitHub release can be verified this way.
After downloading a package, Binstall looks up the [attestations](https://docs.github.com/en/actions/concepts/security/artifact-attestations) that the repository hosting the release has for its SHA-256 digest, with one GitHub API request, and accepts the package if one of them verifies and is either:

- the release attestation GitHub makes for every asset of an [immutable release](https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases), for this repository and release tag, or
- [SLSA provenance](https://slsa.dev/provenance/v1) signed by a GitHub Actions workflow of this repository, for example with [`actions/attest`](https://github.com/actions/attest) (`actions/attest-build-provenance`). Other attestations, such as SBOMs, are not accepted, as `gh attestation verify` does by default.

If either names the file, as `actions/attest` and GitHub do, it must be the package's, so another version's or target's package isn't accepted in its place unless it has the same name.

Bundles are verified against the GitHub or Sigstore public-good trusted root, kept up to date as for [Sigstore](#sigstore).
For private repositories, a GitHub token is needed, as for downloading the package itself.

Crates without a `[...signing]` section can be verified this way too: with `--only-signed`, Binstall checks the GitHub attestations of packages downloaded from GitHub releases instead of refusing them.
Without `--only-signed`, attestations are not looked up for such crates, to save the API request.
Attestations are found by the package's digest, so they are looked up after the package is downloaded and extracted.
A crate whose releases have no attestations is therefore downloaded before `--only-signed` rejects it and Binstall moves on to the next source.

A crate signed with another algorithm can require its GitHub attestations too, with `github-attestations = true`:

```toml
[package.metadata.binstall.signing]
algorithm = "minisign"
pubkey = "RWT..."
github-attestations = true
```

Binstall then accepts the package only if both its signature and one of its attestations verify, so a forged package needs both the signing key and control of the repository's releases or GitHub Actions.
It does not help if the crate's metadata on crates.io is compromised, since that holds both the key and the setting.
With `algorithm = "github-attestations"`, `true` and `"if-present"` change nothing.
Binstall older than 1.31 ignores `github-attestations` and checks only the signature.
Any other value makes Binstall refuse the crate's own package, unless `--skip-signatures` is used, and move on to the next source, so that a typo doesn't go unnoticed.
Put values from newer Binstall versions in a `cfg(binstall_version_at_least)` override.

With `github-attestations = "if-present"`, the attestations are checked only if the package has any: if it has none, or they can't be looked up, only the signature is checked.
The same goes if none of them verifies, but one couldn't be downloaded.
Otherwise one of them must verify, so the package is refused if it only has attestations Binstall doesn't accept, such as SBOMs, or ones its built-in trusted roots are too old for.
This does not protect against a forged package: attestations are looked up by the package's digest, so a forged one has none.
It only catches a package swapped for another one whose attestations don't match this release or file name, such as one from another immutable release that has only GitHub's release attestation.
A package with the same file name from another release still passes if it has provenance from the repository's workflows, as it would with `true`.
Use `true` to require them.
It costs one GitHub API request per install (60 an hour without a token); if that takes over 10 seconds, such as when rate limited, the attestations are skipped.
Attestation verification is part of the `github-attestations` cargo feature of cargo-binstall, which is on by default and turns on `sigstore-signing` too.
A build without it refuses packages with `algorithm = "github-attestations"` or `github-attestations = true`, and ignores `github-attestations = "if-present"`.

Packages from [QuickInstall](./SUPPORT.md#quickinstall) are checked as with `true`, on top of QuickInstall's own signature.
Behind a [mirror](./README.md#can-i-use-it-without-access-to-github) of `https://github.com/`, only the signature is checked.

## Just-in-time signing

To reduce the risk of a key being stolen, this scheme supports just-in-time or "keyless" signing.
The idea is to generate a keypair when releasing, use it for signing the packages, save the key in the Cargo.toml before publishing to a registry, and then discard the private key when it's done.
That way, there's no key to steal nor to store securely, and every release is signed by a different key.
And because crates.io is immutable, it's impossible to overwrite the key.

There is one caveat to keep in mind: with the scheme as described above, Binstalling with `--git` may not work:

- If the Cargo.toml in the source contains a partially-filled `[...signing]` section, Binstall will fail.
- If the section contains a different key than the ephemeral one used to sign the packages, Binstall will refuse to install what it sees as corrupt packages.
- If the section is missing entirely, Binstall will work, but of course signatures won't be checked.

The solution here is either:

- Commit the Cargo.toml with the ephemeral public key to the repo when publishing.
- Omit the `[...signing]` section in the source, and write the entire section on publish instead of just filling in the `pubkey`; signatures won't be checked for `--git` installs. Binstall uses this approach.
- Instruct your users to use `--skip-signatures` if they want to install with `--git`.

## Why not X? (signify, ...)

We're open to pull requests adding algorithms!
Sigstore's "keyless" signing is supported, both [generally](#sigstore) and through [GitHub artifact attestations](#github-artifact-attestations).
We chose minisign as the first supported algorithm as it's lightweight, fairly popular, and has zero options to choose from.

## There's a competing project that does package signature verification differently!

[Tell us about it](https://github.com/cargo-bins/cargo-binstall/issues/1)!
We're not looking to fracture the ecosystem here, and will gladly implement support if something exists already.

We'll also work with others in the space to eventually formalise this beyond Binstall, for example around the [`dist-manifest.json`](https://crates.io/crates/cargo-dist-schema) metadata format.

## What's the relationship to crate/registry signing?

There isn't one.
Crate signing is something we're also interested in, and if/when it materialises we'll add support in Binstall for the bits that concern us, but by nature package signing is not related to (source) crate signing.
