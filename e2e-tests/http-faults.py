"""How cargo-binstall copes with a flaky server: error statuses it should
retry, redirects, and a download cut short. The package is
signing/signing-test.tar, installed with --skip-signatures since signing is
tested in signing.py.
"""

import os
import re
import shutil
import ssl
import tempfile

from lib.e2e import HttpsServer, binstall, build_target

serve_dir = tempfile.mkdtemp(prefix="http-faults")
for name in [
    "retry", "bad-gateway", "ratelimit", "down", "no-retry", "cainfo",
    "moved-to", "truncated", "truncated-no-range", "silent", "stalled",
]:
    shutil.copy("signing/signing-test.tar", os.path.join(serve_dir, f"{name}.tar"))

# The responses to give to the first requests for each path, before it is
# served normally.
routes = {
    "/retry.tar": [{"status": 503}, {"status": 503}],
    "/bad-gateway.tar": [{"status": 502}, {"status": 500}],
    "/ratelimit.tar": [{"status": 429, "headers": {"Retry-After": "1"}}],
    "/down.tar": [{"status": 503}] * 6,
    "/no-retry.tar": [{"status": 503}] * 6,
    "/moved.tar": [{"redirect": "/moved-to.tar"}] * 2,
    "/moved-to-http.tar": [{"redirect": "http://user:SECRET@localhost/a.tar?SECRET"}] * 6,
    "/truncated.tar": [{"truncate": 1000}],
    "/truncated-no-range.tar": [{"truncate": 1000}] + [{"ignore_range": True}] * 6,
    "/silent.tar": [{"hang": True}],
    "/stalled.tar": [{"truncate": 1000, "hang": True}],
}

# One target, so that the number of requests doesn't depend on how many
# targets the host has.
target = build_target()

with HttpsServer(serve_dir, routes) as server:

    def install(name, *args, **kwargs):
        return binstall(
            "--force", "--manifest-path", "manifests/signing-Cargo.toml", "--no-confirm",
            "--strategies", "crate-meta-data", "--skip-signatures", "--targets", target,
            "--pkg-url", f"{server.url}/{name}", *args, "signing-test", **kwargs,
        )

    def expect_failure(name, *args, **kwargs):
        exit_code = install(name, *args, check=False, **kwargs).returncode
        assert exit_code == 94, f"Expected {name} to fail with exit code 94, got {exit_code}"

    def requests_for(name):
        return server.requests(f"/{name}")

    def assert_resumed(name):
        """The download of NAME was continued with a Range request."""
        assert any(
            r.method == "GET" and re.fullmatch(r"bytes=[1-9][0-9]*-", r.headers.get("Range", ""))
            for r in requests_for(name)
        ), f"No Range request for {name}"

    # 503 twice, then 200: retried, and installed.
    install("retry.tar")
    assert len(requests_for("retry.tar")) >= 3

    # 502, 500, then 200: transient server errors are retried too.
    install("bad-gateway.tar")
    assert len(requests_for("bad-gateway.tar")) >= 3

    # 429 with Retry-After, then 200.
    install("ratelimit.tar")
    assert len(requests_for("ratelimit.tar")) >= 2

    # 503 every time: give up after a bounded number of attempts, don't hang,
    # and say why.
    result = install("down.tar", check=False, capture=True)
    assert result.returncode == 94
    assert "Failed to check for a package: could not GET " in result.stdout
    down_requests = len(requests_for("down.tar"))
    print(f"down.tar was requested {down_requests} times")
    assert 2 <= down_requests <= 6

    # No retries with CARGO_NET_RETRY=0 (Cargo's net.retry).
    expect_failure("no-retry.tar", env={"CARGO_NET_RETRY": "0"})
    assert len(requests_for("no-retry.tar")) == 1

    # The CA of the server is trusted with only CARGO_HTTP_CAINFO set to it.
    install("cainfo.tar", env={
        "BINSTALL_HTTPS_ROOT_CERTS": "../crates/binstalk-downloader/tests/root-certificates/isrg-root-x2.pem",
        "CARGO_HTTP_CAINFO": os.environ["BINSTALL_HTTPS_ROOT_CERTS"],
    })
    assert len(requests_for("cainfo.tar")) >= 1

    # A redirect is followed.
    install("moved.tar")
    assert len(requests_for("moved-to.tar")) >= 1

    # One to plain http is refused, without showing the secrets in its url.
    output = install("moved-to-http.tar", check=False, capture=True).stdout
    assert "URL scheme is not allowed" in output
    assert "SECRET" not in output

    # Nor are those in `pkg-url` shown, not even when debugging.
    output = install("retry.tar?SECRET", "--log-level", "debug", capture=True).stdout
    assert "SECRET" not in output

    # A download cut short is continued with a Range request. The GET that
    # found the package is the download, so that is the only other request.
    install("truncated.tar")
    assert_resumed("truncated.tar")
    assert len(requests_for("truncated.tar")) == 2

    # One that can't be continued, since the server answers the Range request
    # with the whole file again, fails, and installs nothing.
    root = tempfile.mkdtemp(prefix="http-faults-root")
    expect_failure("truncated-no-range.tar", "--root", root)
    bin_dir = os.path.join(root, "bin")
    installed_files = os.listdir(bin_dir) if os.path.isdir(bin_dir) else []
    assert not installed_files, f"A truncated download installed something: {installed_files}"

    # A server that accepts the request and never answers it, and one that
    # stops sending partway through the body: given up on after
    # `--http-timeout` (or `CARGO_HTTP_TIMEOUT`) instead of waiting forever,
    # then retried, and installed. The timeout also covers setting up the
    # connection, so it leaves room for that on a busy or emulated runner.
    # The wait counts towards the resolution timeout, so that is raised past
    # it.
    timeout = 15
    output = install(
        "silent.tar", "--http-timeout", str(timeout), "--maximum-resolution-timeout", "120",
        capture=True,
    ).stdout
    assert len(requests_for("silent.tar")) == 2
    # Given up on after --http-timeout, not the 30 s default. Timed with
    # cargo-binstall's own clock, which adds the retry and the install to the
    # wait but not starting the process: from outside, the same install has
    # taken 50 to 95 s under Rosetta on a busy runner, while cargo-binstall
    # was done in 16 s.
    done_in = re.search(r"Done in ([0-9.]+)s$", output, re.MULTILINE)
    assert done_in, "No `Done in N s` in the output of silent.tar"
    took = float(done_in[1])
    assert timeout <= took < 30, f"silent.tar took {took} s"

    install(
        "stalled.tar", "--maximum-resolution-timeout", "120",
        env={"CARGO_HTTP_TIMEOUT": str(timeout)},
    )
    assert_resumed("stalled.tar")
    assert len(requests_for("stalled.tar")) == 2

# Git indexes and `--git` use the same root certificates and minimum TLS
# version. The server isn't a git one, so each fails, but it only gets a
# request if the TLS handshake works.
with HttpsServer(serve_dir, max_tls=ssl.TLSVersion.TLSv1_2) as server:
    for source in ["--index", "--git"]:
        for min_tls, requested in [("1.2", True), ("1.3", False)]:
            path = f"/{source}-{min_tls}"
            exit_code = binstall(
                "--no-confirm", "--min-tls-version", min_tls, source, server.url + path,
                "signing-test", check=False,
            ).returncode
            assert exit_code != 0
            assert bool(server.requests(f"{path}/info/refs")) == requested, path
