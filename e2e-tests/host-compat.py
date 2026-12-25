"""A downloaded binary that can't run on this host (it needs a newer glibc,
or the musl dynamic loader on a glibc host) is skipped in favour of the
next detected target, unless the targets were given with --targets.

The fixtures are copies of the host's own `true`, patched like a binary
built elsewhere would be. Linux only.
"""

import glob
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile

from lib.e2e import HttpsServer, binstall, build_target, write_tar

# The fixtures are binaries of this host's architecture, which cargo-binstall
# only checks when it is built for that architecture too, and not when it runs
# through an emulator such as qemu-user.
arch = platform.machine()
binstall_target = build_target()
if not binstall_target.startswith(f"{arch}-"):
    print(f"cargo-binstall is built for {binstall_target}, not for this {arch} host, skipping")
    sys.exit(0)

true_bin = os.path.realpath(shutil.which("true"))
with open(true_bin, "rb") as f:
    true_data = f.read()

interp = re.search(
    r"interpreter: (.*)\]$",
    subprocess.run(["readelf", "-l", true_bin], check=True, capture_output=True, text=True).stdout,
    re.MULTILINE,
)
if not interp or b"GLIBC_2." not in true_data:
    print(f"{true_bin} is not a dynamically linked glibc program, skipping")
    sys.exit(0)
glibc_interp = interp[1]

serve_dir = tempfile.mkdtemp(prefix="host-compat")


def make_tar(target, old=None, new=None):
    """Make SERVE_DIR/signing-test-TARGET.tar, holding a copy of `true` as
    signing-test, with every OLD in it replaced by NEW, NUL padded to the
    same length so that no offset moves.
    """
    data = true_data
    if old is not None:
        old, new = old.encode(), new.encode()
        assert len(new) <= len(old) and old in data, (old, new)
        data = data.replace(old, new.ljust(len(old), b"\0"))
    write_tar(os.path.join(serve_dir, f"signing-test-{target}.tar"), {"signing-test": data})


def installed_data(root):
    with open(os.path.join(root, "bin", "signing-test"), "rb") as f:
        return f.read()


gnu = f"{arch}-unknown-linux-gnu"
musl = f"{arch}-unknown-linux-musl"

with HttpsServer(serve_dir) as server:

    def install(root, *args, **kwargs):
        return binstall(
            "--force", "--manifest-path", "manifests/signing-Cargo.toml", "--no-confirm",
            "--strategies", "crate-meta-data", "--skip-signatures",
            "--pkg-url", f"{server.url}/signing-test-{{ target }}.tar",
            "--bin-dir", "{ bin }", "--root", root, *args, "signing-test", **kwargs,
        )

    # The gnu build needs a glibc from the future, so the musl one is
    # installed.
    make_tar(gnu, "GLIBC_2.", "GLIBC_9.")
    make_tar(musl)
    root = tempfile.mkdtemp()
    result = install(root, capture=True)
    assert "can't run on this system: it needs GLIBC_9." in result.stdout
    assert installed_data(root) == true_data

    # Given explicitly, the target is trusted: the gnu build is installed as
    # is.
    root = tempfile.mkdtemp()
    install(root, "--targets", gnu)
    assert installed_data(root) != true_data, f"--targets {gnu} installed the musl build"

    # A musl build linked dynamically can't run without the musl loader.
    musl_interp = f"/lib/ld-musl-{arch}.so.1"
    if not os.path.exists(musl_interp):
        for path in glob.glob(os.path.join(serve_dir, "*.tar")):
            os.remove(path)
        make_tar(musl, glibc_interp, musl_interp)
        root = tempfile.mkdtemp()
        result = install(root, check=False, capture=True)
        assert result.returncode != 0, "a dynamically linked musl binary was installed"
        assert "dynamically linked against musl libc" in result.stdout
        assert not os.path.exists(os.path.join(root, "bin", "signing-test"))

    # `cfg(binstall_host_glibc_has = "VERSION")` overrides pick the package
    # by the host's glibc, the default one if none matches or the targets
    # are given explicitly.
    have = re.search(rb"GLIBC_(2\.[0-9.]+)\0", true_data)[1].decode()
    with open("manifests/signing-Cargo.toml") as f:
        manifest = f.read().split("[package.metadata.binstall.signing]")[0]
    manifest += f"""pkg-url = "{server.url}/default-{{ target }}.tar"

[package.metadata.binstall.overrides.'cfg(binstall_host_glibc_has = "9.99")']
pkg-url = "{server.url}/future-{{ target }}.tar"
"""
    for name, data in ("default", b"default"), ("future", b"future"), ("have", b"have"):
        write_tar(os.path.join(serve_dir, f"{name}-{gnu}.tar"), {"signing-test": data})

    def install_by_glibc(manifest, *args, check=True):
        manifest_path = os.path.join(tempfile.mkdtemp(), "Cargo.toml")
        with open(manifest_path, "w") as f:
            f.write(manifest)
        root = tempfile.mkdtemp()
        result = binstall(
            "--force", "--manifest-path", manifest_path, "--no-confirm",
            "--strategies", "crate-meta-data", "--skip-signatures",
            "--bin-dir", "{ bin }", "--root", root, *args, "signing-test",
            check=check, capture=not check,
        )
        return installed_data(root) if check else result

    assert install_by_glibc(manifest) == b"default"
    manifest += f"""
[package.metadata.binstall.overrides.'cfg(binstall_host_glibc_has = "{have}")']
pkg-url = "{server.url}/have-{{ target }}.tar"
"""
    assert install_by_glibc(manifest) == b"have", f"the package for glibc {have} wasn't picked"
    assert install_by_glibc(manifest, "--targets", gnu) == b"default"

    # A crate asking about more than 255 versions is refused.
    manifest += "".join(
        f"""
[package.metadata.binstall.overrides.'cfg(binstall_host_glibc_has = "2.{minor}")']
pkg-url = "{server.url}/have-{{ target }}.tar"
"""
        for minor in range(100, 354)
    )
    result = install_by_glibc(manifest, check=False)
    assert result.returncode != 0, "a crate asking about 256 glibc versions was installed"
    assert "asks about 256 glibc versions" in result.stdout
