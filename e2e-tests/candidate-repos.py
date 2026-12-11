"""A `pkg-url` into a repository other than the crate's own, on a host that
isn't a known git hosting service, and that repository has moved. Its
candidates are checked and downloaded where it redirects to, without a
redirect for each request, and it is looked up once for all the crates
installed together.
"""

import os
import tempfile

from lib.e2e import HttpsServer, binstall, build_target, installed, write_tar

CRATES = {"b3sum": "1.5.0", "cargo-watch": "8.4.0"}

serve_dir = tempfile.mkdtemp(prefix="candidate-repos")
for bin, version in CRATES.items():
    release_dir = os.path.join(serve_dir, "new", "repo", "releases", "download", f"{bin}-{version}")
    os.makedirs(release_dir)
    # `.exe` too, so that `{ binary-ext }` finds it on Windows.
    write_tar(
        os.path.join(release_dir, f"{bin}.tgz"),
        {name: f"#!/bin/sh\necho {bin}\n".encode() for name in [bin, f"{bin}.exe"]},
    )

# /old/repo redirects to /new/repo. Only the repository itself does, so a
# candidate asked for where it was isn't found. Only the first few requests
# are routed, more than one lookup takes, so that a second lookup would
# still be seen.
routes = {"/old/repo": [{"redirect": "/new/repo", "status": 301}] * 4}

# One target, so that the number of requests doesn't depend on how many
# targets the host has.
target = build_target()

with HttpsServer(serve_dir, routes) as server:
    binstall(
        "--no-confirm", "--strategies", "crate-meta-data", "--targets", target,
        "--pkg-url",
        f"{server.url}/old/repo/releases/download/{{ name }}-{{ version }}/{{ name }}.tgz",
        "--pkg-fmt", "tgz", "--bin-dir", "{ bin }{ binary-ext }",
        *(f"{bin}@{version}" for bin, version in CRATES.items()),
    )

    for bin in CRATES:
        assert installed(bin), f"{bin} was not installed"

    # The repository is looked up once, for both crates.
    lookups = len(server.requests("/old/repo"))
    assert lookups == 1, f"Expected /old/repo to be looked up once, got {lookups} lookups"

    # No candidate is asked for where it was.
    assert not any(r.path.startswith("/old/repo/") for r in server.requests()), (
        "A candidate was asked for in the repository it moved from"
    )

    # Each package is found with the GET that downloads it.
    for bin, version in CRATES.items():
        path = f"/new/repo/releases/download/{bin}-{version}/{bin}.tgz"
        gets = [r for r in server.requests(path) if r.method == "GET"]
        assert len(gets) == 1, f"Expected one GET of {path}, got {len(gets)}"
