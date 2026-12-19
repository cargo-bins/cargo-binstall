"""Helpers for the e2e tests written in Python.

A test is run by run_tests.sh as `python -u TEST.py CARGO_BINSTALL [ARGS...]`
from e2e-tests, with CARGO_HOME set to an empty directory, and imports this
as `from lib.e2e import ...`. Only the standard library is used, and the
`openssl` command to make certificates.

HttpsServer serves a local directory over HTTPS in this process, so that a
test can install from fixtures instead of the internet, or get responses the
internet won't give, and then check what was requested:

    with HttpsServer(serve_dir, routes={"/a.tar": [{"status": 503}]}) as server:
        binstall("--pkg-url", f"{server.url}/a.tar", ...)
        assert len(server.requests("/a.tar")) == 2
"""

import functools
import http.server
import io
import os
import re
import shlex
import socket
import socketserver
import ssl
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from dataclasses import dataclass
from email.message import Message
from email.utils import formatdate

CARGO_BINSTALL = sys.argv[1]
CARGO_HOME = os.environ["CARGO_HOME"]
# What `{ binary-ext }` is for the host.
EXE = ".exe" if os.name == "nt" else ""


def run(*args, check=True, env=None, capture=False, **kwargs):
    """Run a command, printing it first like bash's `set -x`.

    ENV is added to the environment, and printed too, but for the values of
    tokens, passwords and secrets. With CAPTURE, what it prints (stdout and
    stderr together) is printed once it exits, and returned as the result's
    stdout too.
    """
    prefix = [
        f"{name}={'***' if re.search('TOKEN|PASSWORD|SECRET', name) else value}"
        for name, value in (env or {}).items()
    ]
    print("+", shlex.join(prefix + [str(arg) for arg in args]))
    if env:
        kwargs["env"] = {**os.environ, **env}
    if capture:
        kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    result = subprocess.run(args, check=False, **kwargs)
    if capture:
        print(result.stdout, end="")
    if check:
        result.check_returncode()
    return result


def binstall(*args, **kwargs):
    """Run `cargo-binstall binstall ARGS...`."""
    return run(CARGO_BINSTALL, "binstall", *args, **kwargs)


def build_target():
    """The target cargo-binstall was built for."""
    out = subprocess.run(
        [CARGO_BINSTALL, "-vV"], check=True, capture_output=True, text=True
    ).stdout
    for line in out.splitlines():
        if line.startswith("build-target: "):
            return line[len("build-target: ") :]
    raise RuntimeError(f"no build-target in `cargo-binstall -vV`:\n{out}")


def installed(name, root=CARGO_HOME):
    """Whether binary NAME is in ROOT/bin, with the host's `.exe` if any."""
    return os.path.exists(os.path.join(root, "bin", name + EXE))


def write_tar(path, files):
    """Write a tarball, gzipped if PATH ends in `.tgz`, of FILES.

    FILES maps a name, which may have `/` in it, to its bytes, written as an
    executable file. The directories above it get an entry each too.
    """
    with tarfile.open(path, "w:gz" if path.endswith(".tgz") else "w") as tar:
        dirs = set()
        for name, data in files.items():
            parts = name.split("/")
            for i in range(1, len(parts)):
                dir = "/".join(parts[:i])
                if dir not in dirs:
                    dirs.add(dir)
                    info = tarfile.TarInfo(dir)
                    info.type = tarfile.DIRTYPE
                    info.mode = 0o755
                    tar.addfile(info)
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(data))


@dataclass(repr=False)
class Request:
    method: str
    path: str
    headers: Message
    # For a request answered with a "hang", when the client hung up, in
    # time.monotonic() seconds.
    hung_up_at: float | None = None

    def __repr__(self):
        range_header = self.headers.get("Range")
        return f"{self.method} {self.path}" + (f" Range: {range_header}" if range_header else "")


class HttpsServer:
    """Serve DIRECTORY over HTTPS on localhost while used as a context manager.

    On entering, it makes a throwaway CA and a localhost leaf certificate
    signed by it (rustls rejects a CA certificate used as the server's own),
    starts serving on a free port, on both ::1 and 127.0.0.1 where the OS
    allows it, and sets these for the commands the test runs:

    - BINSTALL_HTTPS_ROOT_CERTS, so cargo-binstall trusts the CA
    - NO_PROXY/no_proxy, so a proxy from the environment is bypassed

    `url` is like https://localhost:12345 (no trailing slash).

    ROUTES maps a path to a list of responses to give, in order, to the
    requests for that path (HEAD and GET alike); once the list is used up,
    the path is served from DIRECTORY as usual. Each response is one of:

        {"status": 503, "headers": {"Retry-After": "1"}}
            that status, with those headers and an empty body
        {"redirect": "/other", "status": 302}
            a redirect; status defaults to 302
        {"truncate": 100}
            the file from DIRECTORY with its full Content-Length, but only
            the first 100 bytes of it before the connection is closed
        {"ignore_range": True}
            the whole file with a 200, even if a range was asked for
        {"truncate": 100, "hang": True}
            the same, but the connection is kept open, with nothing more
            sent, until the client hangs up
        {"hang": True}
            no response at all until the client hangs up

    Otherwise a `Range: bytes=N-` request for a file is answered with a 206
    and the rest of the file from byte N, unless an `If-Range` doesn't match
    the file's `Last-Modified`.

    AUTH, if given, is a `(PREFIX, TOKEN)` pair: a request for a path that
    starts with PREFIX gets a 401 with `WWW-Authenticate: Cargo`, like a
    private cargo registry's, unless its `Authorization` header is TOKEN.
    """

    def __init__(self, directory, routes=None, auth=None):
        self.directory = directory
        self.routes = {path: list(responses) for path, responses in (routes or {}).items()}
        self.auth = auth
        self._requests = []
        self._sent = []
        # The number of connections being answered, so that the logs are read
        # only once they are complete: the client can be done with a
        # response, and even have exited, before the server gets to log it.
        self._busy = 0
        self._cond = threading.Condition()

    def __enter__(self):
        cert_dir = tempfile.mkdtemp(prefix="https-server")
        _make_certs(cert_dir)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(*(os.path.join(cert_dir, f) for f in ["server.pem", "server.key"]))

        handler = functools.partial(_Handler, directory=self.directory)
        try:
            self._httpd = _Server6(self, tls, ("::", 0), handler)
        except OSError:
            self._httpd = _Server(self, tls, ("127.0.0.1", 0), handler)
        threading.Thread(target=self._httpd.serve_forever, daemon=True).start()

        self.url = f"https://localhost:{self._httpd.server_address[1]}"
        os.environ["BINSTALL_HTTPS_ROOT_CERTS"] = os.path.join(cert_dir, "ca.pem")
        no_proxy = ",".join(filter(None, ["localhost,127.0.0.1,::1", os.environ.get("NO_PROXY")]))
        os.environ["NO_PROXY"] = os.environ["no_proxy"] = no_proxy
        return self

    def __exit__(self, *exc):
        self._httpd.shutdown()
        self._httpd.server_close()

    def requests(self, path=None):
        """The requests for PATH (without the query), or all of them."""
        self._wait_idle()
        return [r for r in self._requests if path is None or r.path == path]

    def downloads(self, path):
        """How often the whole body of PATH (or the rest of it, for a range)
        was sent for a GET.

        That tells a download from a request whose response wasn't read: for
        a file larger than the socket buffers hold, that one doesn't count.
        """
        self._wait_idle()
        return self._sent.count(path)

    def clear(self):
        """Forget the requests and downloads so far."""
        self._wait_idle()
        self._requests.clear()
        self._sent.clear()

    def _wait_idle(self):
        with self._cond:
            if not self._cond.wait_for(lambda: self._busy == 0, timeout=60):
                raise TimeoutError("HTTPS server was still answering requests after a minute")

    def _count_busy(self, n):
        with self._cond:
            self._busy += n
            self._cond.notify_all()


class _Server(http.server.ThreadingHTTPServer):
    request_queue_size = 128

    def __init__(self, https_server, tls, *args):
        self.https_server = https_server
        self.tls = tls
        super().__init__(*args)

    def server_bind(self):
        # Not HTTPServer.server_bind, which looks up the host's FQDN.
        socketserver.TCPServer.server_bind(self)
        self.server_name = "localhost"
        self.server_port = self.server_address[1]

    def process_request(self, request, client_address):
        # Counted from accepting the connection, in this thread, until the
        # handler's thread is done with it.
        self.https_server._count_busy(1)
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.https_server._count_busy(-1)

    def handle_error(self, request, client_address):
        error = sys.exc_info()[1]
        if isinstance(error, OSError):
            # Expected, such as a client that doesn't read a whole response.
            print(f"HTTPS server: {error!r}")
        else:
            super().handle_error(request, client_address)

    def finish_request(self, request, client_address):
        # The TLS handshake is done here, in the connection's own thread, so
        # that a slow client doesn't hold up the others.
        request = self.tls.wrap_socket(request, server_side=True)
        try:
            super().finish_request(request, client_address)
        finally:
            self.shutdown_request(request)


class _Server6(_Server):
    address_family = socket.AF_INET6

    def server_bind(self):
        self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        super().server_bind()


class _Handler(http.server.SimpleHTTPRequestHandler):
    @property
    def https_server(self):
        return self.server.https_server

    def log_request(self, code="-", size="-"):
        """Leave it to next_action, which logs every request."""

    def url_path(self):
        return self.path.split("?", 1)[0]

    def log_sent(self):
        with self.https_server._cond:
            self.https_server._sent.append(self.url_path())

    def next_action(self):
        path = self.url_path()
        server = self.https_server
        request = self.record = Request(self.command, path, self.headers)
        # Printed as it comes, so that it shows among cargo-binstall's logs.
        print(f"HTTPS server: {request}")
        with server._cond:
            server._requests.append(request)
            if server.auth is not None:
                prefix, token = server.auth
                if path.startswith(prefix) and self.headers.get("Authorization") != token:
                    return {"status": 401, "headers": {"WWW-Authenticate": "Cargo"}}
            actions = server.routes.get(path)
            return actions.pop(0) if actions else None

    def copyfile(self, source, outputfile):
        super().copyfile(source, outputfile)
        outputfile.flush()
        self.log_sent()

    def wait_for_hang_up(self):
        """Send nothing (more), until the client closes the connection."""
        try:
            while self.rfile.read(1):
                pass
        except OSError:
            pass
        self.record.hung_up_at = time.monotonic()

    def handle_action(self, action):
        if action is None:
            return False

        if "redirect" in action:
            self.send_response(action.get("status", 302))
            self.send_header("Location", action["redirect"])
            self.send_header("Content-Length", "0")
            self.end_headers()
        elif action.get("ignore_range"):
            del self.headers["Range"]
            return False
        elif "truncate" in action:
            path = self.translate_path(self.path)
            with open(path, "rb") as f:
                data = f.read()
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Last-Modified", formatdate(os.path.getmtime(path), usegmt=True))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data[: action["truncate"]])
                self.wfile.flush()
                if action.get("hang"):
                    self.wait_for_hang_up()
            self.close_connection = True
        elif action.get("hang"):
            self.wait_for_hang_up()
            self.close_connection = True
        else:
            self.send_response(action["status"])
            for name, value in action.get("headers", {}).items():
                self.send_header(name, value)
            self.send_header("Content-Length", "0")
            self.end_headers()

        return True

    def serve_range(self):
        """Answer `Range: bytes=N-` with a 206, returning whether it did."""
        range_header = self.headers.get("Range", "")
        if not range_header.startswith("bytes=") or not range_header.endswith("-"):
            return False
        path = self.translate_path(self.path)
        if not os.path.isfile(path):
            return False

        last_modified = formatdate(os.path.getmtime(path), usegmt=True)
        if_range = self.headers.get("If-Range")
        if if_range is not None and if_range != last_modified:
            return False

        with open(path, "rb") as f:
            data = f.read()
        start = int(range_header[len("bytes=") : -1])
        if start >= len(data):
            return False

        self.send_response(206)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Range", f"bytes {start}-{len(data) - 1}/{len(data)}")
        self.send_header("Content-Length", str(len(data) - start))
        self.send_header("Last-Modified", last_modified)
        self.end_headers()
        self.wfile.write(data[start:])
        self.wfile.flush()
        self.log_sent()
        return True

    def do_GET(self):
        if not self.handle_action(self.next_action()) and not self.serve_range():
            super().do_GET()

    def do_HEAD(self):
        if not self.handle_action(self.next_action()):
            super().do_HEAD()


def _make_certs(cert_dir):
    """Make ca.pem, and server.pem + server.key for localhost signed by it."""
    with open(os.path.join(cert_dir, "ca.cnf"), "w") as f:
        f.write(
            """\
[req]
prompt = no
distinguished_name = dn
x509_extensions = ext

[dn]
CN = cargo-binstall e2e test CA

[ext]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
"""
        )
    with open(os.path.join(cert_dir, "server.cnf"), "w") as f:
        f.write(
            """\
[req]
prompt = no
distinguished_name = dn

[dn]
CN = localhost

[ext]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature, keyEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost, IP:127.0.0.1, IP:::1
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid, issuer
"""
        )

    def openssl(*args):
        # Its output only matters if it fails.
        result = subprocess.run(["openssl", *args], cwd=cert_dir, capture_output=True, text=True)
        if result.returncode != 0:
            print(result.stdout, result.stderr, sep="")
            result.check_returncode()

    # P-256 keys: much faster to make than RSA, and accepted by every
    # platform verifier.
    openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", "ca.key")
    openssl(
        "req", "-x509", "-new", "-sha256", "-days", "2",
        "-key", "ca.key", "-config", "ca.cnf", "-out", "ca.pem",
    )
    openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", "server.key")
    openssl(
        "req", "-new", "-sha256",
        "-key", "server.key", "-config", "server.cnf", "-out", "server.csr",
    )
    openssl(
        "x509", "-req", "-sha256", "-days", "2", "-in", "server.csr",
        "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial",
        "-extfile", "server.cnf", "-extensions", "ext", "-out", "server.pem",
    )
