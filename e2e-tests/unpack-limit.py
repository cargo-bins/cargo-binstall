"""Archives that unpack to more than `--max-unpack-size` (or
`BINSTALL_MAX_UNPACK_SIZE`) are refused as possible decompression bombs,
and leave nothing behind.
"""

import glob
import gzip
import os
import shutil
import tarfile
import tempfile
import zipfile

from lib.e2e import HttpsServer, binstall

# 64 MiB of compressed zeros, about 64 KiB on the wire: over the 16 MiB cap
# set below, well under the default one.
SIZE = 64 << 20
CHUNK = b"\0" * (1 << 20)


def write_zeros(f, size):
    for _ in range(size // len(CHUNK)):
        f.write(CHUNK)


class Zeros:
    """A file of SIZE zero bytes, read without holding them in memory."""

    def __init__(self, size):
        self.left = size

    def read(self, n=-1):
        n = self.left if n < 0 else min(n, self.left)
        self.left -= n
        return b"\0" * n


# bomb.gz is SIZE zero bytes gzipped; bomb.zip and bomb.tgz each hold a file
# `payload` of SIZE zero bytes. All of them shrink zeros about a thousandfold.
serve_dir = tempfile.mkdtemp(prefix="unpack-limit-serve")
with gzip.open(os.path.join(serve_dir, "bomb.gz"), "wb") as f:
    write_zeros(f, SIZE)
with zipfile.ZipFile(os.path.join(serve_dir, "bomb.zip"), "w") as zf:
    info = zipfile.ZipInfo("payload")
    info.external_attr = 0o100755 << 16
    info.compress_type = zipfile.ZIP_DEFLATED
    with zf.open(info, "w", force_zip64=True) as f:
        write_zeros(f, SIZE)
with tarfile.open(os.path.join(serve_dir, "bomb.tgz"), "w:gz") as tar:
    info = tarfile.TarInfo("payload")
    info.size = SIZE
    info.mode = 0o755
    tar.addfile(info, Zeros(SIZE))
for name in sorted(os.listdir(serve_dir)):
    print(name, os.path.getsize(os.path.join(serve_dir, name)))

root = tempfile.mkdtemp(prefix="unpack-limit-root")


def leftovers():
    """What an install left in ROOT besides its binaries."""
    return glob.glob(os.path.join(root, "cargo-binstall*"))


def clear_root():
    for name in os.listdir(root):
        path = os.path.join(root, name)
        shutil.rmtree(path) if os.path.isdir(path) else os.remove(path)


with HttpsServer(serve_dir) as server:

    def install(name, *args, **kwargs):
        """Install from NAME, in the format its extension names."""
        return binstall(
            *args, "--force", "--manifest-path", "manifests/unpack-limit-Cargo.toml",
            "--no-confirm", "--disable-strategies", "compile", "--strategies", "crate-meta-data",
            "--root", root, "--pkg-url", f"{server.url}/{name}", "--pkg-fmt", name.split(".")[-1],
            "unpack-limit-test", **kwargs,
        )

    def expect_bomb(name, *args, **kwargs):
        """Installing must fail on the unpack limit and leave nothing behind."""
        result = install(name, *args, check=False, capture=True, **kwargs)
        assert result.returncode != 0, f"Expected installing {name} to fail"
        assert "possible decompression bomb" in result.stdout
        installed = glob.glob(os.path.join(root, "bin", "unpack-limit-test*"))
        assert not installed + leftovers(), f"{name} was installed or left files behind"

    for ext in ["gz", "zip", "tgz"]:
        expect_bomb(f"bomb.{ext}", "--max-unpack-size", "16MiB")
        expect_bomb(f"bomb.{ext}", env={"BINSTALL_MAX_UNPACK_SIZE": "16MiB"})

        # Under the default cap.
        install(f"bomb.{ext}")
        assert glob.glob(os.path.join(root, "bin", "unpack-limit-test*"))
        assert not leftovers(), f"Installing {ext} left files behind: {leftovers()}"
        clear_root()

        # `--no-cleanup` keeps the extracted package.
        install(f"bomb.{ext}", "--no-cleanup")
        assert any(
            files for dir in leftovers() for _, _, files in os.walk(dir)
        ), f"--no-cleanup kept no file of {ext}"
        clear_root()
