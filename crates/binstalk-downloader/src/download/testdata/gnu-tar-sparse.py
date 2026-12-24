"""Write gnu-tar-sparse.tgz: GNU tar 1.35 pax 1.0 sparse files.

    python3 gnu-tar-sparse.py

The layouts, and the bytes of the data regions, are those of
`sparse_files_from_gnu_tar` in ../tar_reader.rs. The archive differs a
little each run: GNU tar puts its PID in the name of each sparse member.
"""

import os
import subprocess
import tempfile

KIB = 1024
MIB = 1024 * KIB

# name: (size, [(offset, length) of each data region])
LAYOUTS = {
    "hole-first": (MIB + 4 * KIB, [(MIB, 4 * KIB)]),
    "hole-last": (MIB, [(0, 4 * KIB)]),
    "holes-between": (MIB + 700, [(0, 4 * KIB), (64 * KIB, 8 * KIB), (MIB, 700)]),
    "all-hole": (MIB, []),
    "many-regions": (600 * 8 * KIB, [(i * 8 * KIB, 4 * KIB) for i in range(600)]),
    "no-hole": (3000, [(0, 3000)]),
}


def byte(index, offset):
    return (offset * 31 + index * 7) % 255 + 1


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    with tempfile.TemporaryDirectory() as tmp:
        for index, (name, (size, regions)) in enumerate(LAYOUTS.items()):
            with open(os.path.join(tmp, name), "wb") as file:
                file.truncate(size)
                for offset, length in regions:
                    file.seek(offset)
                    file.write(bytes(byte(index, o) for o in range(offset, offset + length)))
        subprocess.run(
            ["tar", "--sparse", "--sparse-version=1.0", "--format=posix", "--mode=644",
             "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner",
             "--pax-option=delete=atime,delete=ctime",
             "--use-compress-program=gzip -n",
             "-cf", os.path.join(here, "gnu-tar-sparse.tgz"), *LAYOUTS],
            cwd=tmp, check=True,
        )


main()
