"""A private sparse registry with `auth-required`, whose index and crate
downloads need `Authorization: secret-token`, and the ways to give
cargo-binstall that token: `cargo:token`, an external credential provider
speaking cargo's credential provider protocol, and the keychain of Windows
(https://doc.rust-lang.org/cargo/reference/credential-provider-protocol.html).
"""

import hashlib
import io
import json
import os
import shutil
import stat
import sys
import tarfile
import tempfile

from lib.e2e import CARGO_HOME, HttpsServer, binstall, run

TOKEN = "secret-token"

serve_dir = tempfile.mkdtemp(prefix="registry-auth")
shutil.copy("signing/signing-test.tar", serve_dir)
shutil.copy("signing/signing-test.tar.sig", serve_dir)

# The crate: just the manifest of signing-test, whose binary is
# signing/signing-test.tar.
crate = io.BytesIO()
with tarfile.open(fileobj=crate, mode="w:gz") as tar:
    for name, path in [
        ("Cargo.toml", "manifests/signing-Cargo.toml"),
        ("src/main.rs", os.devnull),
    ]:
        with open(path, "rb") as f:
            data = f.read()
        info = tarfile.TarInfo(f"signing-test-0.1.0/{name}")
        info.size = len(data)
        tar.addfile(info, io.BytesIO(data))
crate = crate.getvalue()
cksum = hashlib.sha256(crate).hexdigest()

# Only the private registry needs the token, not the release assets.
with HttpsServer(serve_dir, auth=("/private/", TOKEN)) as server:
    # Two copies of the index: a private one that needs the token, and a
    # public one that does not.
    for registry in ["private", "public"]:
        os.makedirs(f"{serve_dir}/{registry}/index/si/gn")
        os.makedirs(f"{serve_dir}/{registry}/dl")
        with open(f"{serve_dir}/{registry}/dl/signing-test-0.1.0.crate", "wb") as f:
            f.write(crate)
        with open(f"{serve_dir}/{registry}/index/si/gn/signing-test", "w") as f:
            entry = {"name": "signing-test", "vers": "0.1.0", "deps": [], "cksum": cksum,
                     "features": {}, "yanked": False}
            f.write(json.dumps(entry) + "\n")
        with open(f"{serve_dir}/{registry}/index/config.json", "w") as f:
            config = {"dl": f"{server.url}/{registry}/dl/{{crate}}-{{version}}.crate"}
            if registry == "private":
                config["auth-required"] = True
            json.dump(config, f)

    def write_config(extra=""):
        with open(os.path.join(CARGO_HOME, "config.toml"), "w") as f:
            f.write(f"""{extra}

[registries.private]
index = "sparse+{server.url}/private/index/"

[registries.public]
index = "sparse+{server.url}/public/index/"
""")

    def install(registry, **kwargs):
        server.clear()
        return binstall(
            "--force", "--no-confirm", "--registry", registry,
            "--strategies", "crate-meta-data",
            "--pkg-url", f"{server.url}/signing-test.tar",
            "signing-test@0.1.0", **kwargs,
        )

    def authorized(path):
        """Whether every request for PATH carried the token."""
        requests = server.requests(path)
        assert requests, f"no request for {path}"
        return all(r.headers.get("Authorization") == TOKEN for r in requests)

    # No token: the registry refuses the request, and cargo-binstall says that
    # it needs one.
    write_config()
    result = install("private", check=False, capture=True)
    assert result.returncode != 0, "Installed without a token"
    assert "registry requires authentication" in result.stdout

    # `cargo:token`, the default provider, with the token from the environment.
    install("private", env={"CARGO_REGISTRIES_PRIVATE_TOKEN": TOKEN})
    assert authorized("/private/index/si/gn/signing-test")
    assert authorized("/private/dl/signing-test-0.1.0.crate")

    # An external credential provider, written in Python. On Windows, where a
    # script can't be spawned as a program, it is run through a .bat file.
    provider_dir = tempfile.mkdtemp(prefix="registry-auth-provider")
    requests_log = os.path.join(provider_dir, "requests")
    script = os.path.join(provider_dir, "provider.py")
    with open(script, "w") as f:
        # E2E_PROVIDER picks the response: the token (default), one not to cache
        # (never), not-found, or an error.
        f.write(f"""import json, os, sys
assert sys.argv[1:] == ["--cargo-plugin"], sys.argv
print(json.dumps({{"v": [1]}}), flush=True)
request = sys.stdin.readline()
with open({requests_log!r}, "a") as log:
    log.write(request)
mode = os.environ.get("E2E_PROVIDER", "token")
if mode == "not-found":
    response = {{"Err": {{"kind": "not-found"}}}}
elif mode == "error":
    response = {{"Err": {{"kind": "other", "message": "vault is locked"}}}}
else:
    response = {{"Ok": {{"kind": "get", "token": {TOKEN!r}, "cache": "never" if mode == "never" else "session",
                        "operation_independent": True}}}}
print(json.dumps(response), flush=True)
""")
    if os.name == "nt":
        provider = os.path.join(provider_dir, "provider.bat")
        with open(provider, "w") as f:
            f.write(f'@"{sys.executable}" "{script}" %*\n')
    else:
        provider = os.path.join(provider_dir, "provider")
        with open(provider, "w") as f:
            f.write(f"#!/bin/sh\nexec '{sys.executable}' '{script}' \"$@\"\n")
        os.chmod(provider, os.stat(provider).st_mode | stat.S_IXUSR)

    # Providers listed later are tried first. The provider is named through
    # an alias, since its path may have spaces, which the
    # whitespace-separated strings of global-credential-providers can't hold.
    write_config(f"""[registry]
global-credential-providers = ["cargo:token", "e2e-provider"]

[credential-alias]
e2e-provider = [{json.dumps(provider)}, "--some-arg"]""")

    # It is not run for a registry that does not ask for a token.
    install("public")
    assert not os.path.exists(requests_log)

    install("private")
    assert authorized("/private/index/si/gn/signing-test")
    assert authorized("/private/dl/signing-test-0.1.0.crate")

    # It is run once, with the headers of the 401 response to config.json.
    with open(requests_log) as f:
        requests = [json.loads(line) for line in f]
    assert len(requests) == 1, requests
    request = requests[0]
    assert request["kind"] == "get", request
    assert request["operation"] == "read", request
    assert request["args"] == ["--some-arg"], request
    assert request["registry"]["index-url"] == f"sparse+{server.url}/private/index/", request
    assert request["registry"]["name"] == "private", request
    assert any(h.lower() == "www-authenticate: cargo" for h in request["registry"]["headers"]), request

    def provider_requests():
        with open(requests_log) as f:
            requests = [json.loads(line) for line in f]
        os.remove(requests_log)
        return requests

    provider_requests()

    # A token not to be cached is asked for before every request, always with
    # the headers of the 401 response.
    install("private", env={"E2E_PROVIDER": "never"})
    assert authorized("/private/dl/signing-test-0.1.0.crate")
    requests = provider_requests()
    assert len(requests) == 3, requests
    assert all("headers" in request["registry"] for request in requests), requests

    # A provider without the token: the next one, `cargo:token`, is tried.
    install("private", env={"E2E_PROVIDER": "not-found", "CARGO_REGISTRIES_PRIVATE_TOKEN": TOKEN})
    assert authorized("/private/dl/signing-test-0.1.0.crate")
    assert len(provider_requests()) == 1

    # A provider failing: the install fails, saying why.
    result = install("private", env={"E2E_PROVIDER": "error"}, check=False, capture=True)
    assert result.returncode != 0, "Installed though the provider failed"
    assert "Failed to get a token for registry private" in result.stdout, result.stdout
    assert "vault is locked" in result.stdout, result.stdout
    provider_requests()

    # `--index` with the private registry's index: the global providers are
    # asked, without a registry name.
    server.clear()
    binstall(
        "--force", "--no-confirm", "--index", f"sparse+{server.url}/private/index/",
        "--strategies", "crate-meta-data",
        "--pkg-url", f"{server.url}/signing-test.tar",
        "signing-test@0.1.0",
    )
    assert authorized("/private/dl/signing-test-0.1.0.crate")
    (request,) = provider_requests()
    assert "name" not in request["registry"], request

    # The keychain of the system, with a token stored by `cargo login`. Only on
    # Windows: macOS asks the user, and libsecret needs a desktop session.
    if os.name == "nt":
        write_config("""[registry]
global-credential-providers = ["cargo:wincred"]""")
        # The CA of the test server says nothing about revoked certificates.
        env = {
            "CARGO_HTTP_CAINFO": os.environ["BINSTALL_HTTPS_ROOT_CERTS"],
            "CARGO_HTTP_CHECK_REVOKE": "false",
        }
        run("cargo", "login", "--registry", "private", input=TOKEN, text=True, env=env)
        try:
            install("private")
        finally:
            run("cargo", "logout", "--registry", "private", env=env)
        assert authorized("/private/dl/signing-test-0.1.0.crate")
