"""Updating a crate removes the bins that its new version doesn't have any more. If only
some of its bins are installed, the others it still has are kept, and stay recorded.
"""

import io
import os
import tarfile
import tempfile

from lib.e2e import CARGO_HOME, EXE, HttpsServer, binstall, build_target, run

serve_dir = tempfile.mkdtemp(prefix="old-bins")
bin_dir = os.path.join(CARGO_HOME, "bin")
target = build_target()


def release(version, bins):
    """Serve the package of a version, and return the directory of its manifest."""
    with tarfile.open(os.path.join(serve_dir, f"{version}.tgz"), "w:gz") as tar:
        for bin in bins:
            info = tarfile.TarInfo(bin + EXE)
            info.size, info.mode = len(version), 0o755
            tar.addfile(info, io.BytesIO(version.encode()))
    manifest_dir = tempfile.mkdtemp(prefix="old-bins-manifest")
    with open(os.path.join(manifest_dir, "Cargo.toml"), "w") as f:
        f.write(
            f'[package]\nname = "tool"\nversion = "{version}"\n'
            + "".join(f'[[bin]]\nname = "{bin}"\npath = "main.rs"\n' for bin in bins)
        )
    return manifest_dir


def assert_installed(versioned=False, **versions):
    """These bins, and no others, are installed in these versions, and recorded.

    With VERSIONED, each also under a name with its version.
    """
    installed = {}
    for name in os.listdir(bin_dir):
        with open(os.path.join(bin_dir, name)) as f:
            installed[name] = f.read()
    expected = {bin + EXE: version for bin, version in versions.items()}
    if versioned:
        expected |= {f"{bin}-v{version}{EXE}": version for bin, version in versions.items()}
    assert installed == expected, f"{installed} != {expected}"

    # Fails if a recorded bin doesn't exist, and leaves those not recorded.
    run("cargo", "uninstall", "tool")
    assert os.listdir(bin_dir) == []


old = release("0.1.0", ["a", "b"])
new = release("0.2.0", ["a", "c"])

with HttpsServer(serve_dir) as server:

    def install(manifest_dir, *args):
        binstall(
            "--no-confirm", "--strategies", "crate-meta-data", "--targets", target,
            "--manifest-path", manifest_dir, "--pkg-url", f"{server.url}/{{ version }}.tgz",
            "--pkg-fmt", "tgz", "--bin-dir", "{ bin }{ binary-ext }", "tool", *args,
        )

    install(old)
    install(new)
    assert_installed(a="0.2.0", c="0.2.0")

    # `b` is not in the new version, `a` is.
    install(old)
    install(new, "--bin", "c")
    assert_installed(a="0.1.0", c="0.2.0")

    install(old)
    install(new, "--bin", "c")
    install(new, "--force")
    assert_installed(a="0.2.0", c="0.2.0")

    install(old, "--bin", "a")
    # Not "already installed".
    install(old, "--bin", "b")
    assert_installed(a="0.1.0", b="0.1.0")

    install(old, "--versioned")
    install(new, "--versioned")
    assert_installed(versioned=True, a="0.2.0", c="0.2.0")

    # `a` still links to the one with its version.
    install(old, "--versioned")
    install(new, "--versioned", "--bin", "c")
    assert_installed(versioned=True, a="0.1.0", c="0.2.0")

    install(old, "--versioned")
    install(new)
    assert_installed(a="0.2.0", c="0.2.0")
