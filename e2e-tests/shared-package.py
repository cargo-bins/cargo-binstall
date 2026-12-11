"""Crates installed together that are in the same package, such as nushell
and its plugins, download and extract it once.

`--pkg-url` points both crates at one local archive, which has the binaries
of both.
"""

import glob
import io
import os
import tarfile
import tempfile

from lib.e2e import CARGO_HOME, HttpsServer, binstall, build_target, installed

BINS = ["b3sum", "cargo-watch"]

serve_dir = tempfile.mkdtemp(prefix="shared-package")
with tarfile.open(os.path.join(serve_dir, "shared.tgz"), "w:gz", compresslevel=1) as tar:

    def add(name, data, mode):
        info = tarfile.TarInfo(name)
        info.size = len(data)
        info.mode = mode
        tar.addfile(info, io.BytesIO(data))

    for bin in BINS:
        # `.exe` too, so that `{ binary-ext }` finds it on Windows.
        for name in [bin, f"{bin}.exe"]:
            add(name, f"#!/bin/sh\necho {bin}\n".encode(), 0o755)
    # Random, so that it doesn't compress: much more than the socket buffers
    # hold, so that the server only counts it as downloaded if it was read.
    add("padding", os.urandom(16 << 20), 0o644)

# One target, so that the number of requests doesn't depend on how many
# targets the host has.
target = build_target()

with HttpsServer(serve_dir) as server:

    def install_both(bin_dir, *args):
        binstall(
            "--no-confirm", "--strategies", "crate-meta-data", "--targets", target,
            "--pkg-url", f"{server.url}/shared.tgz", "--pkg-fmt", "tgz",
            "--bin-dir", bin_dir, *args, "b3sum@1.5.0", "cargo-watch@8.4.0",
        )

        for bin in BINS:
            assert installed(bin), f"{bin} was not installed"

        # Each crate checks that the package exists with a GET request, and
        # the one that downloads it reads that response, the other one
        # doesn't.
        downloads = server.downloads("/shared.tgz")
        assert downloads == 1, f"Expected shared.tgz to be downloaded once, got {downloads}"

    install_both("{ bin }{ binary-ext }")

    # With a `bin-dir` that is the same file for both crates, installing it
    # leaves it where it is, so the crate that installs second still finds it.
    server.clear()
    for bin in BINS:
        for path in glob.glob(os.path.join(CARGO_HOME, "bin", f"{bin}*")):
            os.remove(path)

    install_both("b3sum{ binary-ext }", "--force")
