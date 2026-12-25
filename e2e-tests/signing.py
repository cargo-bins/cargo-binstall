"""Signature checks: a signed package installs, one whose signature doesn't
match or that has none is refused, whatever the flags, unless signatures
are skipped.
"""

import hashlib
import os
import shutil
import tempfile
import time

from lib.e2e import HttpsServer, binstall

# signing/signing-test.tar, signed by signing/minisign.key, plus two broken
# copies of it: one whose signature no longer matches, one without a
# signature at all.
serve_dir = tempfile.mkdtemp(prefix="signing-serve")
shutil.copy("signing/signing-test.tar", serve_dir)
shutil.copy("signing/signing-test.tar.sig", serve_dir)
with open("signing/signing-test.tar", "rb") as f:
    package = f.read()
with open(os.path.join(serve_dir, "tampered.tar"), "wb") as f:
    f.write(package + b"tampered")
shutil.copy("signing/signing-test.tar.sig", os.path.join(serve_dir, "tampered.tar.sig"))
shutil.copy("signing/signing-test.tar", os.path.join(serve_dir, "unsigned.tar"))
# The same package signed with `ssh-keygen -Y sign -n file` by the key in
# signing/ssh.pub.
shutil.copy("signing/signing-test.tar", os.path.join(serve_dir, "ssh.tar"))
shutil.copy("signing/signing-test.tar.sshsig", os.path.join(serve_dir, "ssh.tar.sig"))
with open(os.path.join(serve_dir, "ssh-tampered.tar"), "wb") as f:
    f.write(package + b"tampered")
shutil.copy("signing/signing-test.tar.sshsig", os.path.join(serve_dir, "ssh-tampered.tar.sig"))
# The same package signed with `gpg --detach-sign` by the key in
# signing/openpgp.asc.
shutil.copy("signing/signing-test.tar", os.path.join(serve_dir, "openpgp.tar"))
shutil.copy("signing/signing-test.tar.gpgsig", os.path.join(serve_dir, "openpgp.tar.sig"))
with open(os.path.join(serve_dir, "openpgp-tampered.tar"), "wb") as f:
    f.write(package + b"tampered")
shutil.copy("signing/signing-test.tar.gpgsig", os.path.join(serve_dir, "openpgp-tampered.tar.sig"))

with HttpsServer(serve_dir) as server:

    manifest = "manifests/signing-Cargo.toml"

    def install(name, *args, **kwargs):
        return binstall(
            "--force", "--manifest-path", manifest, "--no-confirm",
            "--strategies", "crate-meta-data",
            "--pkg-url", f"{server.url}/{name}", *args, "signing-test", **kwargs,
        )

    def expect_failure(reason, name, *args):
        """The install must fail, because of REASON rather than anything else."""
        result = install(name, *args, check=False, capture=True)
        assert result.returncode == 94, f"Expected exit code 94, got {result.returncode}"
        assert reason in result.stdout, f"Expected {reason!r} in the output"

    result = install("signing-test.tar", capture=True)
    # Minisign keys get no weak key warning.
    assert "is signed with" not in result.stdout
    install("signing-test.tar", "--only-signed")
    install("signing-test.tar", "--skip-signatures")

    # The manifest has a signing section, so a bad signature is an error
    # whether or not --only-signed is passed.
    expect_failure("Failed to verify signature", "tampered.tar")
    expect_failure("Failed to verify signature", "tampered.tar", "--only-signed")
    install("tampered.tar", "--skip-signatures")

    not_found = "unsigned.tar.sig: HTTP status client error (404"
    expect_failure(not_found, "unsigned.tar")
    expect_failure(not_found, "unsigned.tar", "--only-signed")
    install("unsigned.tar", "--skip-signatures")

    # Signed with an algorithm this Binstall doesn't know: skipped with a
    # warning, refused with --only-signed before any request, and no
    # signature is asked for either way.
    manifest = "manifests/signing-unknown-Cargo.toml"
    server.clear()
    result = install("unsigned.tar", capture=True)
    assert "skipping signature verification" in result.stdout
    sig_requests = [r for r in server.requests() if r.path.endswith(".sig")]
    assert not sig_requests, f"No signature should be requested: {sig_requests}"
    server.clear()
    expect_failure("algorithm from a newer Binstall", "unsigned.tar", "--only-signed")
    assert not server.requests(), f"--only-signed should refuse before any request: {server.requests()}"

    manifest = "manifests/signing-ssh-Cargo.toml"
    result = install("ssh.tar", capture=True)
    assert "Verified signature for package 'signing-test': ssh-ed25519 key SHA256:" in result.stdout
    assert "Package 'signing-test' is signed with an Ed25519 key SHA256:" in result.stdout
    install("ssh.tar", "--only-signed")
    expect_failure("SSH signature does not match the package", "ssh-tampered.tar")
    # A minisign signature is not an SSH signature.
    expect_failure("Signature file is not a valid SSH signature", "signing-test.tar")

    manifest = "manifests/signing-openpgp-Cargo.toml"
    result = install("openpgp.tar", capture=True)
    assert "Verified signature for package 'signing-test': OpenPGP key" in result.stdout
    assert "Package 'signing-test' is signed with an Ed25519 key " in result.stdout
    install("openpgp.tar", "--only-signed")
    expect_failure("OpenPGP signature does not match the package", "openpgp-tampered.tar")
    # A minisign signature is not an OpenPGP signature.
    expect_failure("Signature file is invalid", "signing-test.tar")

# A manifest with an Ed25519 key for old versions and, behind
# cfg(binstall_version_at_least), an SLH-DSA key whose signature is in
# `.minisig2`: this version must check the `.minisig2` and never fall back to
# the `.sig`.
dual_dir = tempfile.mkdtemp(prefix="signing-dual")
shutil.copy("signing/signing-test.tar", os.path.join(dual_dir, "pq-only.tar"))
shutil.copy("signing/signing-test.tar.minisig2", os.path.join(dual_dir, "pq-only.tar.minisig2"))
shutil.copy("signing/signing-test.tar", os.path.join(dual_dir, "classic-only.tar"))
shutil.copy("signing/signing-test.tar.sig", os.path.join(dual_dir, "classic-only.tar.sig"))
with open(os.path.join(dual_dir, "tampered.tar"), "wb") as f:
    f.write(package + b"tampered")
shutil.copy("signing/signing-test.tar.minisig2", os.path.join(dual_dir, "tampered.tar.minisig2"))
shutil.copy("signing/signing-test.tar.sig", os.path.join(dual_dir, "tampered.tar.sig"))
# Signed with the Ed25519 key where the SLH-DSA one is expected.
shutil.copy("signing/signing-test.tar", os.path.join(dual_dir, "wrong-key.tar"))
shutil.copy("signing/signing-test.tar.sig", os.path.join(dual_dir, "wrong-key.tar.minisig2"))

with HttpsServer(dual_dir) as server:

    def install_dual(name, *args, **kwargs):
        return binstall(
            "--force", "--manifest-path", "manifests/signing-dual-key-Cargo.toml", "--no-confirm",
            "--strategies", "crate-meta-data",
            "--pkg-url", f"{server.url}/{name}", *args, "signing-test", **kwargs,
        )

    def expect_dual_failure(reason, name):
        result = install_dual(name, check=False, capture=True)
        assert result.returncode == 94, f"Expected exit code 94, got {result.returncode}"
        assert reason in result.stdout, f"Expected {reason!r} in the output"

    server.clear()
    install_dual("pq-only.tar", "--only-signed")
    assert not any(r.path.endswith(".sig") for r in server.requests()), (
        "the Ed25519 .sig must not be requested when the SLH-DSA key applies"
    )
    expect_dual_failure("classic-only.tar.minisig2: HTTP status client error (404", "classic-only.tar")
    expect_dual_failure("Failed to verify signature", "tampered.tar")
    expect_dual_failure("Signature does not match the package's public key", "wrong-key.tar")

# GitHub attestations while the GitHub API is rate limited, with one package
# per bin.
release_path = "gh/cargo-bins/signing-e2e-test/releases/download/v0.1.0"
mirror_dir = tempfile.mkdtemp(prefix="signing-attestations")
release_dir = os.path.join(mirror_dir, *release_path.split("/"))
os.makedirs(release_dir)
targets = ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"]
for target in targets:
    for bin in ["one", "two"]:
        path = os.path.join(release_dir, f"{target}-{bin}.tar")
        shutil.copy("signing/signing-test.tar", path)
        shutil.copy("signing/signing-test.tar.sig", f"{path}.sig")
attested_manifest = os.path.join(mirror_dir, "Cargo.toml")
attestations_path = (
    f"/api/repos/cargo-bins/signing-e2e-test/attestations/sha256:{hashlib.sha256(package).hexdigest()}"
)


def install_rate_limited(github_attestations):
    """Install with that `github-attestations` setting, returning the result
    and the packages whose signature was asked for."""
    with open("manifests/signing-Cargo.toml") as f:
        manifest = f.read()
    bin = '[[bin]]\nname = "{}"\npath = "src/main.rs"\n'
    manifest = manifest.replace(bin.format("signing-test"), bin.format("one") + bin.format("two"))
    manifest = manifest.replace('pkg-fmt = "tar"', 'pkg-fmt = "tar"\nbin-dir = "signing-test"')
    with open(attested_manifest, "w") as f:
        # The signing section is the last one.
        f.write(f"{manifest.rstrip()}\ngithub-attestations = {github_attestations}\n")
    rate_limited = {
        "status": 403,
        "headers": {
            "x-ratelimit-remaining": "0",
            "x-ratelimit-reset": str(int(time.time()) + 3000),
        },
    }
    with HttpsServer(mirror_dir, {attestations_path: [rate_limited]}) as server:
        result = binstall(
            "--force", "--manifest-path", attested_manifest, "--no-confirm",
            "--strategies", "crate-meta-data", "--targets", ",".join(targets),
            "--mirror", f"https://github.com/={server.url}/gh/",
            "--mirror", f"https://api.github.com/={server.url}/api/",
            "--pkg-url",
            "https://github.com/cargo-bins/signing-e2e-test/releases/download/v0.1.0/{ target }-{ bin }.tar",
            "signing-test",
            # Anything but the mirror, which is in NO_PROXY, goes to a closed
            # port. A fake token keeps CI's real one from being sent anywhere.
            env={"HTTPS_PROXY": "http://127.0.0.1:9", "GITHUB_TOKEN": "ghp_e2eSigningTestTokenNotSent"},
            check=False, capture=True,
        )
        assert len(server.requests(attestations_path)) == 1
        return result, [
            os.path.basename(r.path) for r in server.requests() if r.path.endswith(".sig")
        ]


# Required: once the first package ran into the limit, no other is downloaded.
# The GETs that find them are dropped unread, and no signature is asked for.
result, signatures = install_rate_limited("true")
assert result.returncode == 94, f"Expected exit code 94, got {result.returncode}"
assert "its GitHub attestations can't be looked up" in result.stdout
assert signatures == [f"{targets[0]}-one.tar.sig"], signatures

# If present: they are skipped, and the packages are installed.
result, signatures = install_rate_limited('"if-present"')
assert result.returncode == 0, f"Expected exit code 0, got {result.returncode}"
assert signatures == [f"{targets[0]}-{bin}.tar.sig" for bin in ["one", "two"]], signatures
