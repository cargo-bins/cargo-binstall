#!/bin/bash
# Regenerates the sshsig fixtures used by src/signing/ssh.rs with OpenSSH
# 10.6 or newer (for mldsa44-ed25519 keys).

set -euxo pipefail

cd "$(dirname "$0")"

key_dir="$(mktemp -d)"
trap 'rm -rf "$key_dir"' EXIT

printf 'binstall sshsig test message\n' >message

gen() {
    ssh-keygen -q -N '' -C "binstall-test-$1" -t "${@:2}" -f "$key_dir/$1"
    cp "$key_dir/$1.pub" "$1.pub"
}

sign() {
    ssh-keygen -Y sign -f "$key_dir/$1" "${@:3}" <message >"$2.sig"
}

gen ed25519 ed25519
gen ecdsa256 ecdsa -b 256
gen ecdsa384 ecdsa -b 384
gen ecdsa521 ecdsa -b 521
gen rsa rsa -b 3072
gen rsa8192 rsa -b 8192
gen mldsa44-ed25519 mldsa44-ed25519
# Too short to be trusted.
gen rsa1024 rsa -b 1024

for key in ed25519 ecdsa256 ecdsa384 ecdsa521 rsa rsa8192 rsa1024 mldsa44-ed25519; do
    sign "$key" "$key" -n file
done
# The default message hash is sha512; cover sha256 too.
sign rsa rsa-sha256 -n file -O hashalg=sha256
cp rsa.pub rsa-sha256.pub
# A signature for another purpose must not be accepted.
sign ed25519 ed25519-git-namespace -n git

ssh-keygen -l -f ed25519.pub | cut -d' ' -f2 >ed25519.fingerprint

# The reserved field is not signed: OpenSSH accepts a signature whatever it
# holds, so set it to `x`.
python3 -I - ed25519.sig ed25519-reserved.sig <<'EOF'
import base64, struct, sys

lines = open(sys.argv[1]).read().split()
blob = base64.b64decode("".join(lines[3:-3]))  # drop the armor
pos = 6 + 4  # magic, version
for _ in range(2):  # public key, namespace
    pos += 4 + struct.unpack(">I", blob[pos : pos + 4])[0]
assert blob[pos : pos + 4] == b"\0\0\0\0", "reserved is not empty"
blob = blob[:pos] + struct.pack(">I", 1) + b"x" + blob[pos + 4 :]
b64 = base64.b64encode(blob).decode()
with open(sys.argv[2], "w") as out:
    out.write("-----BEGIN SSH SIGNATURE-----\n")
    out.writelines(b64[i : i + 70] + "\n" for i in range(0, len(b64), 70))
    out.write("-----END SSH SIGNATURE-----\n")
EOF

# ssh-keygen always pads RSA signatures to the modulus size.
python3 -I generate_short_rsa.py message

# A security key signature, crafted since it needs no real key: it is refused
# before verification.
python3 -I - sk-ed25519 <<'EOF'
import base64, os, struct, sys

s = lambda b: struct.pack(">I", len(b)) + b
algo = b"sk-ssh-ed25519@openssh.com"
key = s(algo) + s(os.urandom(32)) + s(b"ssh:")
sig = s(algo) + s(os.urandom(64)) + b"\x01" + struct.pack(">I", 1)
blob = b"SSHSIG" + struct.pack(">I", 1) + s(key) + s(b"file") + s(b"") + s(b"sha512") + s(sig)
b64 = base64.b64encode(blob).decode()
with open(sys.argv[1] + ".sig", "w") as out:
    out.write("-----BEGIN SSH SIGNATURE-----\n")
    out.writelines(b64[i : i + 70] + "\n" for i in range(0, len(b64), 70))
    out.write("-----END SSH SIGNATURE-----\n")
with open(sys.argv[1] + ".pub", "w") as out:
    out.write(f"{algo.decode()} {base64.b64encode(key).decode()} binstall-test-{sys.argv[1]}\n")
EOF

# An RSA key over the 8192-bit cap, crafted since ssh-keygen would take long:
# it is refused before verification.
python3 -I - rsa8200 <<'EOF'
import base64, os, struct, sys

s = lambda b: struct.pack(">I", len(b)) + b
mpint = lambda b: s(b"\0" + b if b[0] & 0x80 else b)
n = bytes([0x80 | os.urandom(1)[0]]) + os.urandom(1024)  # 8200 bits
key = s(b"ssh-rsa") + mpint(b"\x01\x00\x01") + mpint(n)
sig = s(b"rsa-sha2-512") + s(os.urandom(len(n)))
blob = b"SSHSIG" + struct.pack(">I", 1) + s(key) + s(b"file") + s(b"") + s(b"sha512") + s(sig)
b64 = base64.b64encode(blob).decode()
with open(sys.argv[1] + ".sig", "w") as out:
    out.write("-----BEGIN SSH SIGNATURE-----\n")
    out.writelines(b64[i : i + 70] + "\n" for i in range(0, len(b64), 70))
    out.write("-----END SSH SIGNATURE-----\n")
with open(sys.argv[1] + ".pub", "w") as out:
    out.write(f"ssh-rsa {base64.b64encode(key).decode()} binstall-test-{sys.argv[1]}\n")
EOF

# Cross-check against OpenSSH itself.
for key in ed25519 ecdsa256 ecdsa384 ecdsa521 rsa rsa8192 rsa-sha256 rsa-short mldsa44-ed25519; do
    printf 'test %s\n' "$(cat "$key.pub")" >"$key_dir/allowed"
    ssh-keygen -Y verify -f "$key_dir/allowed" -I test -n file -s "$key.sig" <message
done

printf 'test %s\n' "$(cat ed25519.pub)" >"$key_dir/allowed"
ssh-keygen -Y verify -f "$key_dir/allowed" -I test -n file -s ed25519-reserved.sig <message
