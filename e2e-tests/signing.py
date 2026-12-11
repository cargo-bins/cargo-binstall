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

    manifest = "manifests/signing-openpgp-Cargo.toml"
    result = install("openpgp.tar", capture=True)
    assert "Verified signature for package 'signing-test': OpenPGP key" in result.stdout
    assert "Package 'signing-test' is signed with an Ed25519 key " in result.stdout
    install("openpgp.tar", "--only-signed")
    expect_failure("OpenPGP signature does not match the package", "openpgp-tampered.tar")
    # A minisign signature is not an OpenPGP signature.
    expect_failure("Signature file is invalid", "signing-test.tar")
