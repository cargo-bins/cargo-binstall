"""Each binary of the crate is downloaded from its own package, because
pkg-url contains `{ bin }`.
"""

import gzip
import os
import tempfile

from lib.e2e import CARGO_HOME, EXE, HttpsServer, binstall, installed, run, write_tar

serve_dir = tempfile.mkdtemp(prefix="per-bin-serve")
for dir in ["bin", "gz", "tgz"]:
    os.mkdir(os.path.join(serve_dir, dir))

for bin in ["per-bin-a", "per-bin-b"]:
    # The binaries only need to be told apart, not run.
    data = f"{bin}\n".encode()
    with open(os.path.join(serve_dir, "bin", bin + EXE), "wb") as f:
        f.write(data)

    # A single binary compressed without a tarball.
    with open(os.path.join(serve_dir, "gz", f"{bin}.gz"), "wb") as f:
        f.write(gzip.compress(data))

    # A tarball with the binary in a dir named after it rather than after
    # the crate, the only dir at its top, which bin-dir is inferred to.
    write_tar(os.path.join(serve_dir, "tgz", f"{bin}.tgz"), {f"{bin}-v0.1.0/{bin}{EXE}": data})


def check_installed(*bins):
    """Each of BINS is installed, from its own package."""
    for bin in bins:
        with open(os.path.join(CARGO_HOME, "bin", bin + EXE), "rb") as f:
            assert f.read() == f"{bin}\n".encode(), f"{bin} is not from its own package"


def check_not_installed(*bins):
    for bin in bins:
        assert not installed(bin), f"{bin} should not be installed"


with HttpsServer(serve_dir) as server:

    def install(pkg_url, *args, **kwargs):
        return binstall(
            "--force", "--manifest-path", "manifests/per-bin-pkg-url-Cargo.toml", "--no-confirm",
            "--strategies", "crate-meta-data", "--pkg-url", f"{server.url}/{pkg_url}",
            "per-bin-test", *args, **kwargs,
        )

    # Raw binaries: both required bins are installed, the optional one whose
    # package is missing is skipped.
    install("bin/{ bin }{ binary-ext }", "--pkg-fmt", "bin")
    check_installed("per-bin-a", "per-bin-b")
    check_not_installed("per-bin-extra")
    assert any(r.method == "GET" for r in server.requests(f"/bin/per-bin-extra{EXE}"))
    run("cargo", "uninstall", "per-bin-test")
    check_not_installed("per-bin-a", "per-bin-b")

    # Only the package of the requested binary is looked for.
    server.clear()
    install("bin/{ bin }{ binary-ext }", "--pkg-fmt", "bin", "--bin", "per-bin-b")
    check_installed("per-bin-b")
    check_not_installed("per-bin-a")
    assert not any(r.path.startswith("/bin/per-bin-a") for r in server.requests()), (
        "The package of per-bin-a was looked for, though only per-bin-b was asked for"
    )
    run("cargo", "uninstall", "per-bin-test")

    # Single binaries compressed without a tarball, with the format guessed
    # from the `.gz` in pkg-url.
    install("gz/{ bin }.gz")
    check_installed("per-bin-a", "per-bin-b")
    run("cargo", "uninstall", "per-bin-test")

    # Tarballs, with bin-dir inferred from their only top dir.
    install("tgz/{ bin }.tgz", "--pkg-fmt", "tgz")
    check_installed("per-bin-a", "per-bin-b")
    run("cargo", "uninstall", "per-bin-test")

    # The package of a required binary is missing, so there is nothing to
    # install.
    exit_code = install("bin/{ bin }-missing", "--pkg-fmt", "bin", check=False).returncode
    assert exit_code == 94, f"Expected exit code 94, got {exit_code}"
    check_not_installed("per-bin-a", "per-bin-b")
