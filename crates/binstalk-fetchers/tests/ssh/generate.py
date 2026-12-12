"""Regenerates the sshsig fixtures used by src/signing/ssh.rs with OpenSSH's
ssh-keygen 10.6 or newer (for mldsa44-ed25519 keys), and checks them with it. The rsa-short fixture also needs the
`cryptography` package (`pip install cryptography`).
"""

import base64
import hashlib
import os
import struct
import subprocess
import tempfile

os.chdir(os.path.dirname(os.path.abspath(__file__)))
key_dir = tempfile.TemporaryDirectory()
MESSAGE = b"binstall sshsig test message\n"
with open("message", "wb") as f:
    f.write(MESSAGE)


def string(b):
    """An SSH string: length, then bytes."""
    return struct.pack(">I", len(b)) + b


def mpint(i):
    return string(i.to_bytes((i.bit_length() + 8) // 8, "big"))


def armor(blob):
    b64 = base64.b64encode(blob).decode()
    lines = "".join(b64[i : i + 70] + "\n" for i in range(0, len(b64), 70))
    return f"-----BEGIN SSH SIGNATURE-----\n{lines}-----END SSH SIGNATURE-----\n"


def sshsig(key, sig, reserved=b""):
    """An sshsig blob (version 1, namespace "file", sha512) of a public key
    blob and a signature blob."""
    return (
        b"SSHSIG" + struct.pack(">I", 1) + string(key) + string(b"file")
        + string(reserved) + string(b"sha512") + string(sig)
    )


def write(name, key, sig):
    """Writes NAME.pub and NAME.sig from a public key blob and an sshsig blob."""
    algorithm = struct.unpack(">I", key[:4])[0]
    with open(f"{name}.pub", "w") as f:
        f.write(f"{key[4 : 4 + algorithm].decode()} {base64.b64encode(key).decode()} binstall-test-{name}\n")
    with open(f"{name}.sig", "w") as f:
        f.write(armor(sig))


def keygen(name, *args):
    path = os.path.join(key_dir.name, name)
    subprocess.run(
        ["ssh-keygen", "-q", "-N", "", "-C", f"binstall-test-{name}", "-f", path, *args],
        check=True, stdin=subprocess.DEVNULL,
    )
    with open(f"{path}.pub") as src, open(f"{name}.pub", "w") as dst:
        dst.write(src.read())


def sign(key, name, *args):
    sig = subprocess.run(
        ["ssh-keygen", "-Y", "sign", "-f", os.path.join(key_dir.name, key), *args],
        check=True, input=MESSAGE, stdout=subprocess.PIPE,
    ).stdout
    with open(f"{name}.sig", "wb") as f:
        f.write(sig)


def verify(key, sig):
    """Checks SIG against KEY.pub with ssh-keygen."""
    allowed = os.path.join(key_dir.name, "allowed")
    with open(f"{key}.pub") as src, open(allowed, "w") as dst:
        dst.write(f"test {src.read()}")
    subprocess.run(
        ["ssh-keygen", "-Y", "verify", "-f", allowed, "-I", "test", "-n", "file", "-s", sig],
        check=True, input=MESSAGE,
    )


keygen("ed25519", "-t", "ed25519")
keygen("ecdsa256", "-t", "ecdsa", "-b", "256")
keygen("ecdsa384", "-t", "ecdsa", "-b", "384")
keygen("ecdsa521", "-t", "ecdsa", "-b", "521")
keygen("rsa", "-t", "rsa", "-b", "3072")
keygen("rsa8192", "-t", "rsa", "-b", "8192")
keygen("mldsa44-ed25519", "-t", "mldsa44-ed25519")
# Too short to be trusted.
keygen("rsa1024", "-t", "rsa", "-b", "1024")

for key in ["ed25519", "ecdsa256", "ecdsa384", "ecdsa521", "rsa", "rsa8192", "rsa1024", "mldsa44-ed25519"]:
    sign(key, key, "-n", "file")
# The default message hash is sha512; cover sha256 too.
sign("rsa", "rsa-sha256", "-n", "file", "-O", "hashalg=sha256")
with open("rsa.pub") as src, open("rsa-sha256.pub", "w") as dst:
    dst.write(src.read())
# A signature for another purpose must not be accepted.
sign("ed25519", "ed25519-git-namespace", "-n", "git")

fingerprint = subprocess.run(
    ["ssh-keygen", "-l", "-f", "ed25519.pub"], check=True, stdout=subprocess.PIPE, text=True
).stdout.split()[1]
with open("ed25519.fingerprint", "w") as f:
    f.write(fingerprint + "\n")

# The reserved field is not signed: OpenSSH accepts a signature whatever it
# holds, so set it to `x`.
with open("ed25519.sig") as f:
    blob = base64.b64decode("".join(f.read().split()[3:-3]))  # drop the armor
pos = 6 + 4  # magic, version
for _ in range(2):  # public key, namespace
    pos += 4 + struct.unpack(">I", blob[pos : pos + 4])[0]
assert blob[pos : pos + 4] == b"\0\0\0\0", "reserved is not empty"
with open("ed25519-reserved.sig", "w") as f:
    f.write(armor(blob[:pos] + string(b"x") + blob[pos + 4 :]))


def short_rsa():
    """An RSA signature one byte shorter than the 2048-bit modulus (leading
    zero stripped), as some agents make. ssh-keygen always pads to the modulus
    size, but OpenSSH left-pads and accepts it, and so does binstall."""
    from cryptography.hazmat.primitives import hashes
    from cryptography.hazmat.primitives.asymmetric import padding, rsa

    signed = b"SSHSIG" + string(b"file") + string(b"") + string(b"sha512") + string(hashlib.sha512(MESSAGE).digest())
    while True:  # about 1 in 256 keys gives a signature with a leading zero
        key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        sig = key.sign(signed, padding.PKCS1v15(), hashes.SHA512())
        if sig[0] == 0:
            break
    public = key.public_key().public_numbers()
    blob = string(b"ssh-rsa") + mpint(public.e) + mpint(public.n)
    write("rsa-short", blob, sshsig(blob, string(b"rsa-sha2-512") + string(sig.lstrip(b"\0"))))


short_rsa()

# A security key signature, crafted since it needs no real key: it is refused
# before verification.
algorithm = b"sk-ssh-ed25519@openssh.com"
key = string(algorithm) + string(os.urandom(32)) + string(b"ssh:")
sig = string(algorithm) + string(os.urandom(64)) + b"\x01" + struct.pack(">I", 1)
write("sk-ed25519", key, sshsig(key, sig))

# An RSA key over the 8192-bit cap, crafted since ssh-keygen would take long:
# it is refused before verification.
n = bytes([0x80 | os.urandom(1)[0]]) + os.urandom(1024)  # 8200 bits
key = string(b"ssh-rsa") + mpint(65537) + mpint(int.from_bytes(n, "big"))
write("rsa8200", key, sshsig(key, string(b"rsa-sha2-512") + string(os.urandom(len(n)))))

# Cross-check against OpenSSH itself.
for key in ["ed25519", "ecdsa256", "ecdsa384", "ecdsa521", "rsa", "rsa8192", "rsa-sha256", "rsa-short", "mldsa44-ed25519"]:
    verify(key, f"{key}.sig")
verify("ed25519", "ed25519-reserved.sig")
