"""When one of a crate's binaries fails to install, no record has the crate, so
those installed before it are removed, unless they replaced a file.
"""

import os
import shutil
import tempfile

from lib.e2e import CARGO_HOME, EXE, HttpsServer, binstall, build_target, installed, write_tar

# In the order they are installed in.
BINS = ["a-replaced", "b-new", "z-blocked"]

serve_dir = tempfile.mkdtemp(prefix="failed-crate")
write_tar(
    os.path.join(serve_dir, "bins.tgz"),
    {f"{bin}{EXE}": f"#!/bin/sh\necho {bin}\n".encode() for bin in BINS},
)

manifest_dir = tempfile.mkdtemp(prefix="failed-crate-manifest")
with open(os.path.join(manifest_dir, "Cargo.toml"), "w") as f:
    f.write(
        '[package]\nname = "failed-crate"\nversion = "0.1.0"\n'
        + "".join(f'[[bin]]\nname = "{bin}"\npath = "main.rs"\n' for bin in BINS)
    )

bin_dir = os.path.join(CARGO_HOME, "bin")
target = build_target()

with HttpsServer(serve_dir) as server:

    def install(*args):
        return binstall(
            "--no-confirm", "--strategies", "crate-meta-data", "--targets", target,
            "--manifest-path", manifest_dir, "--pkg-url", f"{server.url}/bins.tgz",
            "--pkg-fmt", "tgz", "--bin-dir", "{ bin }{ binary-ext }",
            *args, "failed-crate",
            check=False,
        ).returncode

    # A directory with something in it can't be replaced by a binary.
    blocker = os.path.join(bin_dir, f"z-blocked{EXE}")
    os.makedirs(os.path.join(blocker, "dir"))

    a, b = (os.path.join(bin_dir, bin + EXE) for bin in ["a-replaced", "b-new"])
    with open(a, "w") as f:
        f.write("old")

    assert install() == 88
    with open(a) as f:
        assert f.read() != "old", "a-replaced was not installed"
    assert not os.path.exists(b), "b-new was left behind"

    # `--no-track` without `--force` replaces nothing, so a binary left behind
    # would fail the next install too.
    os.remove(a)
    assert install("--no-track") == 88
    assert os.listdir(bin_dir) == [os.path.basename(blocker)]

    shutil.rmtree(blocker)
    assert install("--no-track") == 0
    for bin in BINS:
        assert installed(bin), f"{bin} was not installed"

    # The aliases are made after all binaries.
    for bin in BINS:
        os.remove(os.path.join(bin_dir, bin + EXE))
    os.makedirs(os.path.join(bin_dir, f"z-alias{EXE}", "dir"))
    assert install("--aliases", "z-blocked:z-alias") == 88
    assert not os.path.exists(a) and not os.path.exists(b), "a binary was left behind"
