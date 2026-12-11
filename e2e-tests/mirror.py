"""`--mirror`, `BINSTALL_MIRRORS` and binstall.toml's `[mirrors]`: a package
on github.com is installed from a local mirror of it, which wants basic
auth, without asking anything else. The credentials are in the mirror's
url, or else taken from a cargo registry on the same host or from netrc.
"""

import os
import re
import shutil
import tempfile

from lib.e2e import CARGO_HOME, HttpsServer, binstall, build_target

RELEASE_PATH = "gh/cargo-bins/mirror-e2e-test/releases/download/v0.1.0"
PKG_URL = "https://github.com/cargo-bins/mirror-e2e-test/releases/download/v0.1.0/signing-test.tar"

serve_dir = tempfile.mkdtemp(prefix="mirror")
os.makedirs(os.path.join(serve_dir, *RELEASE_PATH.split("/")))
shutil.copy("signing/signing-test.tar", os.path.join(serve_dir, *RELEASE_PATH.split("/")))

# The first request for each of these is refused, as by a mirror that
# doesn't take the credentials sent to it.
routes = {
    f"/{RELEASE_PATH}/signing-test{ext}": [{"status": 401}] for ext in [".tar", ".tgz", ".tar.gz"]
}

# One target, so that the number of requests doesn't depend on how many
# targets the host has.
target = build_target()

with HttpsServer(serve_dir, routes) as server:
    # user `us`, password `p@ss`
    mirror = "https://github.com/=" + server.url.replace("https://", "https://us:p%40ss@") + "/gh/"
    # base64("us:p@ss")
    auth = "Basic dXM6cEBzcw=="

    def seen():
        """What was asked of the mirror, and with which credentials."""
        return sorted((r.method, r.path, r.headers.get("Authorization")) for r in server.requests())

    def binstall_from_mirror(*args, env=None, **kwargs):
        server.clear()
        return binstall(
            "--force", "--manifest-path", "manifests/signing-Cargo.toml", "--no-confirm",
            "--strategies", "crate-meta-data", "--skip-signatures", "--targets", target,
            *args, "signing-test",
            # Anything but the mirror, which is in NO_PROXY, goes to a closed
            # port. A fake token keeps CI's real one from being sent anywhere.
            env={
                "HTTPS_PROXY": "http://127.0.0.1:9",
                "GITHUB_TOKEN": "ghp_e2eMirrorTestTokenNotSent",
                **(env or {}),
            },
            **kwargs,
        )

    def install(*args, env=None):
        binstall_from_mirror("--pkg-url", PKG_URL, *args, env=env)
        # Everything was asked from the mirror, with its credentials. A
        # request sent elsewhere fails at the closed port, and binstall goes
        # on without it, so it shows up as a missing request.
        assert seen() == [("GET", f"/{RELEASE_PATH}/signing-test.tar", auth)], seen()

    def fails_with_401(*args, env=None):
        """A 401 from the mirror stops the install there, saying why, rather
        than reading as a missing package that other urls are tried for."""
        result = binstall_from_mirror("--mirror", mirror, *args, env=env, check=False, capture=True)
        assert result.returncode != 0, "Installed though the mirror answered 401"
        assert re.search(
            r"checking fetcher GhCrateMeta: .*the mirror answered 401 Unauthorized for .*: "
            r"it rejected the credentials sent to it",
            result.stdout,
        )

    fails_with_401("--pkg-url", PKG_URL)
    assert seen() == [("GET", f"/{RELEASE_PATH}/signing-test.tar", auth)], seen()

    install("--mirror", mirror)

    install(env={"BINSTALL_MIRRORS": mirror})

    settings = os.path.join(serve_dir, "binstall.toml")
    with open(settings, "w") as f:
        f.write(f'[mirrors]\n"https://github.com/" = "{mirror.split("=", 1)[1]}"\n')
    install("--settings", settings)

    # A mirror without credentials in its url: they come from netrc, ...
    mirror = f"https://github.com/={server.url}/gh/"
    netrc = os.path.join(serve_dir, "netrc")
    with open(netrc, "w") as f:
        f.write("machine localhost\n  login us\n  password p@ss\n")
    install("--mirror", mirror, env={"NETRC": netrc})

    # ... or from a cargo registry on the same host, before netrc.
    with open(os.path.join(CARGO_HOME, "config.toml"), "a") as f:
        f.write(f'[registries.e2e-mirror-host]\nindex = "sparse+{server.url}/index/"\n')
    with open(os.path.join(CARGO_HOME, "credentials.toml"), "a") as f:
        f.write('[registries.e2e-mirror-host]\ntoken = "Bearer e2e-registry-token"\n')
    auth = "Bearer e2e-registry-token"
    install("--mirror", mirror, env={"NETRC": netrc})

    # A 401 with several candidates, which are checked at once, here with
    # the registry token from above.
    fails_with_401(
        "--pkg-url", PKG_URL.removesuffix(".tar") + "{ archive-suffix }", "--pkg-fmt", "tgz",
        env={"NETRC": netrc},
    )
    # Which of them were asked depends on timing, but nothing else was.
    allowed = {
        ("GET", "/gh/cargo-bins/mirror-e2e-test/releases/expanded_assets/v0.1.0", auth),
        ("GET", f"/{RELEASE_PATH}/signing-test.tgz", auth),
        ("GET", f"/{RELEASE_PATH}/signing-test.tar.gz", auth),
    }
    assert set(seen()) <= allowed, seen()
