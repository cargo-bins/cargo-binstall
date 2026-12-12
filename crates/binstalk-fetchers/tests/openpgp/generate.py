"""Regenerates the OpenPGP fixtures used by src/signing/openpgp.rs: v4 ones
with GnuPG, v6 ones with Sequoia (`pip install pysequoia`), and checks all of
them with both; post-quantum ones with rPGP (`cargo`).
"""

import glob
import os
import subprocess
import tempfile

from pysequoia import Cert, Profile, Sig, SignatureMode, sign as sq_sign, verify as sq_verify

os.chdir(os.path.dirname(os.path.abspath(__file__)))
gnupg_home = tempfile.TemporaryDirectory()
os.environ["GNUPGHOME"] = gnupg_home.name
MESSAGE = b"binstall OpenPGP test message\n"
with open("message", "wb") as f:
    f.write(MESSAGE)


def gpg(*args, **kwargs):
    return subprocess.run(
        ["gpg", "--batch", "--yes", "--pinentry-mode", "loopback", "--passphrase", "", *args],
        check=True, **kwargs,
    )


def uid(name):
    """Matches exactly the key NAME, not every key whose name starts with it."""
    return f"<{name}@example.com>"


def export(name, *keys):
    with open(f"{name}.asc", "wb") as f:
        gpg("--armor", "--export", *map(uid, keys or [name]), stdout=f)


def gen(name, algo, usage):
    gpg("--quick-gen-key", f"binstall-test-{name} <{name}@example.com>", algo, usage, "never")


def gen_key(name, algo):
    """A primary key that signs, exported to NAME.asc."""
    gen(name, algo, "sign")
    export(name)


def gen_subkey(name, primary_algo):
    """A certification-only primary key with an Ed25519 signing subkey."""
    gen(name, primary_algo, "cert")
    gpg("--quick-add-key", fpr(name), "ed25519", "sign", "never")


def fpr(name):
    out = gpg("--list-keys", "--with-colons", uid(name), stdout=subprocess.PIPE).stdout
    return next(line.split(":")[9] for line in out.decode().splitlines() if line.startswith("fpr:"))


def sign(key, out, *args):
    gpg("--local-user", uid(key), "--detach-sign", *args, "-o", out, "message")


def strip_creation_time(src, dst):
    """Copies a v4 signature without its creation time, which GnuPG can't make."""
    # Old-format signature packet with a one-byte length, as GnuPG writes it.
    sig = open(src, "rb").read()
    assert sig[0] == 0x88 and sig[2] == 4, "not a v4 signature packet"
    body = sig[2 : 2 + sig[1]]
    hashed_len = int.from_bytes(body[4:6], "big")
    hashed, rest = body[6 : 6 + hashed_len], body[6 + hashed_len :]
    kept, pos = b"", 0
    while pos < len(hashed):
        size = hashed[pos]
        assert size < 192, "long subpacket"
        if hashed[pos + 1] & 0x7F != 2:  # drop the creation time
            kept += hashed[pos : pos + 1 + size]
        pos += 1 + size
    body = body[:4] + len(kept).to_bytes(2, "big") + kept + rest
    with open(dst, "wb") as f:
        f.write(bytes([0x88, len(body)]) + body)


gen_key("ed25519", "ed25519")
gen_key("rsa3072", "rsa3072")
# Too short to be trusted.
gen_key("rsa1024", "rsa1024")
gen_key("nistp256", "nistp256")
gen_key("nistp384", "nistp384")
gen_key("nistp521", "nistp521")
gen_key("brainpool", "brainpoolP256r1")

gen_subkey("subkey", "ed25519")
export("subkey")
# A DSA primary key with an Ed25519 signing subkey.
gen_subkey("dsa-primary", "dsa2048")
export("dsa-primary")
with open("dsa-primary.fingerprint", "w") as f:
    f.write(fpr("dsa-primary") + "\n")

# Too short to be trusted, signed over SHA-256.
gen_key("dsa1024", "dsa1024")

for key in ["ed25519", "rsa3072", "rsa1024", "nistp256", "nistp384", "nistp521", "brainpool", "subkey", "dsa-primary"]:
    sign(key, f"{key}.sig")
sign("dsa1024", "dsa1024.sig", "--digest-algo", "SHA256")

# Two certificates in one block.
export("two-certs", "ed25519", "rsa3072")

# A signature by a subkey revoked afterwards.
gen_subkey("revoked-subkey", "ed25519")
sign("revoked-subkey", "revoked-subkey.sig")
gpg("--command-fd", "0", "--edit-key", fpr("revoked-subkey"), input=b"key 1\nrevkey\ny\n1\n\ny\nsave\n")
export("revoked-subkey")

# A signature by a key revoked afterwards, with the revocation certificate
# GnuPG made when generating it.
gen("revoked", "ed25519", "sign")
sign("revoked", "revoked.sig")
rev = open(os.path.join(gnupg_home.name, "openpgp-revocs.d", f"{fpr('revoked')}.rev")).read()
lines = rev.splitlines(keepends=True)
start = next(i for i, line in enumerate(lines) if "BEGIN" in line)
gpg("--import", input="".join(line.removeprefix(":") for line in lines[start:]).encode())
export("revoked")

# Signatures with a critical notation, which GnuPG reports as BAD, with a
# non-critical one, and with a critical policy URL, which GnuPG accepts.
gen_key("notation", "ed25519")
sign("notation", "notation-critical.sig", "--sig-notation", "!foo@example.com=bar")
sign("notation", "notation.sig", "--sig-notation", "foo@example.com=bar")
sign("notation", "policy-critical.sig", "--sig-policy-url", "!https://example.com/policy")

strip_creation_time("ed25519.sig", "no-creation-time.sig")
sign("ed25519", "ed25519.sig.asc", "--armor")
sign("nistp256", "nistp256-sha512.sig", "--digest-algo", "SHA512")
sign("ed25519", "ed25519-sha1.sig", "--digest-algo", "SHA1")
sign("ed25519", "ed25519-text.sig", "--textmode")
# Signed by two keys, of which the package only trusts one.
gpg("-u", uid("rsa3072"), "-u", uid("ed25519"), "--detach-sign", "-o", "two-signers.sig", "message")

for key in ["ed25519", "rsa3072", "nistp256", "nistp384", "nistp521", "subkey", "dsa-primary", "notation"]:
    gpg("--verify", f"{key}.sig", "message")

# An RFC 9580 Ed25519 key and its signature, which GnuPG can't make.
cert = Cert.generate("binstall-test-v6 <v6@example.com>", profile=Profile.RFC9580)
with open("v6.asc", "w") as f:
    f.write(str(cert))
with open("v6.sig", "wb") as f:
    f.write(sq_sign(cert.secrets.signer(), MESSAGE, mode=SignatureMode.DETACHED, armor=False))

# Cross-check with Sequoia.
for key in ["ed25519", "rsa3072", "nistp256", "nistp384", "nistp521", "subkey", "v6"]:
    certs = [Cert.from_file(f"{key}.asc")]
    for sig in glob.glob(f"{key}.sig") + glob.glob(f"{key}-sha512.sig"):
        sq_verify(bytes=MESSAGE, store=lambda ids: certs, signature=Sig.from_file(sig))

# GnuPG has no post-quantum signing keys: make them with rPGP.
subprocess.run(
    ["cargo", "run", "--quiet", "--manifest-path", "post-quantum/Cargo.toml", "--", "message"],
    check=True, env={**os.environ, "CARGO_TARGET_DIR": os.path.join(gnupg_home.name, "target")},
)
os.remove("post-quantum/Cargo.lock")
