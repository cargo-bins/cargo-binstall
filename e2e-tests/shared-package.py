"""Crates installed together that are in the same package, such as nushell
and its plugins, download and extract it once.

`--pkg-url` points both crates at one local archive, which has the binaries
of both.
"""

import glob
import os
import tempfile

from lib.e2e import CARGO_HOME, HttpsServer, binstall, build_target, installed, write_tar

BINS = ["b3sum", "cargo-watch"]

serve_dir = tempfile.mkdtemp(prefix="shared-package")
files = {
    # `.exe` too, so that `{ binary-ext }` finds it on Windows.
    name: f"#!/bin/sh\necho {bin}\n".encode()
    for bin in BINS
    for name in [bin, f"{bin}.exe"]
}
# Random, so that it doesn't compress: much more than the socket buffers
# hold, so that the server only counts it as downloaded if it was read.
files["padding"] = os.urandom(16 << 20)
write_tar(os.path.join(serve_dir, "shared.tgz"), files)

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

    # While a crate that isn't in the package is built from source, the ones
    # installed can be run: none is still open for writing (ETXTBSY).
    if os.name != "nt":
        cargo = os.path.join(serve_dir, "cargo")
        with open(cargo, "w", opener=lambda path, flags: os.open(path, flags, 0o755)) as f:
            f.write("#!/bin/sh\nset -ex\n" + "".join(f'"$CARGO_HOME/bin/{bin}"\n' for bin in BINS))
        binstall(
            "--no-confirm", "--strategies", "crate-meta-data,compile", "--targets", target,
            "--pkg-url", f"{server.url}/shared.tgz", "--pkg-fmt", "tgz", "--force",
            "--bin-dir", "{ bin }{ binary-ext }", "b3sum@1.5.0", "cargo-watch@8.4.0", "hexyl@0.14.0",
            env={"CARGO": cargo},
        )
