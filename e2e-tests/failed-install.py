"""When a crate fails to install, the crates installed before it are recorded.

`--pkg-url` points all crates at one local archive, which has their binaries.
"""

import os
import tempfile

from lib.e2e import CARGO_HOME, EXE, HttpsServer, binstall, build_target, installed, write_tar

# In the order they are installed in.
BINS = ["b3sum", "cargo-watch", "just"]

serve_dir = tempfile.mkdtemp(prefix="failed-install")
write_tar(
    os.path.join(serve_dir, "bins.tgz"),
    {f"{bin}{EXE}": f"#!/bin/sh\necho {bin}\n".encode() for bin in BINS},
)

# A directory with something in it can't be replaced by a binary, so
# cargo-watch fails.
os.makedirs(os.path.join(CARGO_HOME, "bin", f"cargo-watch{EXE}", "dir"))

with HttpsServer(serve_dir) as server:
    result = binstall(
        "--no-confirm", "--strategies", "crate-meta-data", "--targets", build_target(),
        "--pkg-url", f"{server.url}/bins.tgz", "--pkg-fmt", "tgz",
        "--bin-dir", "{ bin }{ binary-ext }",
        "b3sum@1.5.0", "cargo-watch@8.4.0", "just@1.40.0",
        check=False,
    )

assert result.returncode == 88, f"Expected exit code 88, got {result.returncode}"
assert installed("b3sum"), "b3sum was not installed"
assert not installed("just"), "just was installed after the failure"

for manifest in [".crates.toml", ".crates2.json", "binstall/crates-v1.json"]:
    with open(os.path.join(CARGO_HOME, manifest)) as f:
        records = f.read()
    print(f"{manifest}: {records}")
    assert "b3sum" in records, f"b3sum is not recorded in {manifest}"
    assert "cargo-watch" not in records, f"cargo-watch is recorded in {manifest}"
