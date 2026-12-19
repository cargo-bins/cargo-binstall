"""Bins of one file in the package, such as a multicall binary installed
under several names, are stored once: a bin that is a symlink or a hard link
to another one in the package is installed as the same kind of link to it.
"""

import io
import os
import stat
import tarfile
import tempfile

from lib.e2e import CARGO_HOME, EXE, HttpsServer, binstall, build_target

serve_dir = tempfile.mkdtemp(prefix="multicall-bins")
data = b"#!/bin/sh\necho multi\n"
with tarfile.open(os.path.join(serve_dir, "multi.tgz"), "w:gz") as tar:
    info = tarfile.TarInfo("bin")
    info.type, info.mode = tarfile.DIRTYPE, 0o755
    tar.addfile(info)
    info = tarfile.TarInfo(f"bin/multi{EXE}")
    info.size, info.mode = len(data), 0o755
    tar.addfile(info, io.BytesIO(data))
    # Before `multi` in the crate's bins, which must not make it the one
    # installed from the file.
    info = tarfile.TarInfo(f"bin/ls{EXE}")
    info.type, info.linkname = tarfile.SYMTYPE, f"multi{EXE}"
    tar.addfile(info)
    info = tarfile.TarInfo(f"bin/cp{EXE}")
    info.type, info.linkname = tarfile.LNKTYPE, f"bin/multi{EXE}"
    tar.addfile(info)
    info = tarfile.TarInfo(f"bin/cat{EXE}")
    info.size, info.mode = len(data), 0o755
    tar.addfile(info, io.BytesIO(data))

manifest_dir = tempfile.mkdtemp(prefix="multicall-bins-manifest")
with open(os.path.join(manifest_dir, "Cargo.toml"), "w") as f:
    f.write(
        '[package]\nname = "multicall"\nversion = "0.1.0"\n'
        + "".join(f'[[bin]]\nname = "{bin}"\npath = "main.rs"\n' for bin in ["ls", "cp", "cat", "multi"])
    )

bin_dir = os.path.join(CARGO_HOME, "bin")
target = build_target()

with HttpsServer(serve_dir) as server:
    # --no-track without --force installs without replacing anything.
    for args in [["--force"], ["--no-track"]]:
        for name in os.listdir(bin_dir):
            os.remove(os.path.join(bin_dir, name))
        binstall(
            "--no-confirm", "--strategies", "crate-meta-data", "--targets", target,
            "--manifest-path", manifest_dir, "--pkg-url", f"{server.url}/multi.tgz",
            "--pkg-fmt", "tgz", "--bin-dir", "bin/{ bin }{ binary-ext }", *args, "multicall",
        )

        multi, ls, cp, cat = (
            os.path.join(bin_dir, bin + EXE) for bin in ["multi", "ls", "cp", "cat"]
        )
        for path in [multi, ls, cp, cat]:
            with open(path, "rb") as f:
                assert f.read() == data, f"{path} {args}"
        # A symlink, or else a hard link, on Windows too. `cp` would be the
        # same file as `multi` anyway with both on one file system, so the
        # unit tests check that it is linked to the installed `multi`.
        assert os.path.samefile(ls, multi), f"ls is not multi {args}"
        assert os.path.samefile(cp, multi), f"cp is not multi {args}"
        assert not os.path.samefile(cat, multi), f"cat is multi {args}"
        if os.name != "nt":
            for path in [multi, cp]:
                assert stat.S_ISREG(os.lstat(path).st_mode), f"{path} {args}"
            assert os.readlink(ls) == "multi", f"ls is not a symlink to multi {args}"
