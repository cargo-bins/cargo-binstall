"""Release assets named `arm64` or `amd64` rather than Rust's `aarch64` or
`x86_64`: when pkg-url uses `{ target-arch }`, cargo-binstall also tries
those aliases, and renders bin-dir with the one it found.
"""

import os
import tarfile
import tempfile

from lib.e2e import HttpsServer, binstall, write_tar

serve_dir = tempfile.mkdtemp(prefix="target-arch")

# signing/signing-test.tar's binary, under a directory named after the alias,
# so that the install only succeeds if bin-dir uses the alias too.
with tarfile.open("signing/signing-test.tar") as tar:
    binary = tar.extractfile("signing-test").read()
for arch in ["arm64", "amd64"]:
    write_tar(
        os.path.join(serve_dir, f"signing-test-{arch}.tar"),
        {f"signing-test-{arch}/signing-test": binary},
    )

with HttpsServer(serve_dir) as server:
    for arch, alias in [("aarch64", "arm64"), ("x86_64", "amd64")]:
        target = f"{arch}-unknown-linux-gnu"
        root = tempfile.mkdtemp(prefix="target-arch-root")
        binstall(
            "--force", "--manifest-path", "manifests/signing-Cargo.toml", "--no-confirm",
            "--strategies", "crate-meta-data", "--skip-signatures", "--targets", target,
            "--root", root,
            "--pkg-url", f"{server.url}/signing-test-{{ target-arch }}.tar",
            "--bin-dir", "signing-test-{ target-arch }/{ bin }",
            "signing-test",
        )

        # Found under the alias. Rust's name is checked at the same time, so
        # whether its (failing) request was made before the alias won is
        # racy.
        assert server.requests(f"/signing-test-{alias}.tar")
        # A Linux target, so no `.exe` even on Windows.
        assert os.path.isfile(os.path.join(root, "bin", "signing-test"))

    # A target that can't be parsed is refused before anything is asked for.
    asked = len(server.requests())
    result = binstall(
        "--no-confirm", "--index", f"sparse+{server.url}/", "--targets", "x86_64-linux-typo",
        "signing-test", check=False, capture=True,
    )
    assert result.returncode == 97, result.returncode
    assert "x86_64-linux-typo" in result.stdout
    assert len(server.requests()) == asked
