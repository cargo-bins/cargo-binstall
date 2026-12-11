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

    install("signing-test.tar")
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
