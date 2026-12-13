"""Signature checks: a signed package installs, one whose signature doesn't
match or that has none is refused, whatever the flags, unless signatures
are skipped.
"""

import os
import shutil
import tempfile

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
