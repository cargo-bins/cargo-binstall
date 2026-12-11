#!/bin/bash
# Regenerates the OpenPGP fixtures used by src/signing/openpgp.rs: v4 ones
# with GnuPG, v6 ones with Sequoia (`pip install pysequoia`), and checks all
# of them with both; post-quantum ones with rPGP (`cargo`).

set -euxo pipefail

cd "$(dirname "$0")"

GNUPGHOME="$(mktemp -d)"
export GNUPGHOME
trap 'rm -rf "$GNUPGHOME"' EXIT

printf 'binstall OpenPGP test message\n' >message

gpg=(gpg --batch --yes --pinentry-mode loopback --passphrase '')

gen() {
    "${gpg[@]}" --quick-gen-key "binstall-test-$1 <$1@example.com>" "${@:2}" never
    "${gpg[@]}" --armor --export "binstall-test-$1" >"$1.asc"
}

fpr() {
    "${gpg[@]}" --list-keys --with-colons "binstall-test-$1" | awk -F: '/^fpr/ { print $10; exit }'
}

sign() {
    "${gpg[@]}" --local-user "binstall-test-$1" --detach-sign "${@:3}" -o "$2" message
}

gen ed25519 ed25519 sign
gen rsa3072 rsa3072 sign
# Too short to be trusted.
gen rsa1024 rsa1024 sign
gen nistp256 nistp256 sign
gen nistp384 nistp384 sign
gen nistp521 nistp521 sign
gen brainpool brainpoolP256r1 sign

# A certification-only primary key with a signing subkey.
"${gpg[@]}" --quick-gen-key "binstall-test-subkey <subkey@example.com>" ed25519 cert never
"${gpg[@]}" --quick-add-key "$(fpr subkey)" ed25519 sign never
"${gpg[@]}" --armor --export binstall-test-subkey >subkey.asc
# A DSA primary key with an Ed25519 signing subkey.
"${gpg[@]}" --quick-gen-key "binstall-test-dsa-primary <dsa-primary@example.com>" dsa2048 cert never
"${gpg[@]}" --quick-add-key "$(fpr dsa-primary)" ed25519 sign never
"${gpg[@]}" --armor --export binstall-test-dsa-primary >dsa-primary.asc
fpr dsa-primary >dsa-primary.fingerprint

# Too short to be trusted, signed over SHA-256.
gen dsa1024 dsa1024 sign

for key in ed25519 rsa3072 rsa1024 nistp256 nistp384 nistp521 brainpool subkey dsa-primary; do
    sign "$key" "$key.sig"
done
sign dsa1024 dsa1024.sig --digest-algo SHA256

# Two certificates in one block.
"${gpg[@]}" --armor --export binstall-test-ed25519 binstall-test-rsa3072 >two-certs.asc

# A signature by a subkey revoked afterwards.
"${gpg[@]}" --quick-gen-key "binstall-test-revoked-subkey <revoked-subkey@example.com>" ed25519 cert never
"${gpg[@]}" --quick-add-key "$(fpr revoked-subkey)" ed25519 sign never
sign revoked-subkey revoked-subkey.sig
printf 'key 1\nrevkey\ny\n1\n\ny\nsave\n' |
    "${gpg[@]}" --command-fd 0 --edit-key "$(fpr revoked-subkey)"
"${gpg[@]}" --armor --export binstall-test-revoked-subkey >revoked-subkey.asc

# A signature by a key revoked afterwards, with the revocation certificate
# GnuPG made when generating it.
gen revoked ed25519 sign
sign revoked revoked.sig
sed -n '/BEGIN/,$p' "$GNUPGHOME/openpgp-revocs.d/$(fpr revoked).rev" | sed 's/^://' |
    "${gpg[@]}" --import
"${gpg[@]}" --armor --export binstall-test-revoked >revoked.asc
# Signatures with a critical notation, which GnuPG reports as BAD, with a
# non-critical one, and with a critical policy URL, which GnuPG accepts.
gen notation ed25519 sign
sign notation notation-critical.sig --sig-notation '!foo@example.com=bar'
sign notation notation.sig --sig-notation 'foo@example.com=bar'
sign notation policy-critical.sig --sig-policy-url '!https://example.com/policy'
# ed25519.sig without its creation time, which GnuPG can't make.
python3 -I - ed25519.sig no-creation-time.sig <<'EOF'
import sys

# Old-format signature packet with a one-byte length, as GnuPG writes it.
sig = open(sys.argv[1], "rb").read()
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
open(sys.argv[2], "wb").write(bytes([0x88, len(body)]) + body)
EOF
sign ed25519 ed25519.sig.asc --armor
sign nistp256 nistp256-sha512.sig --digest-algo SHA512
sign ed25519 ed25519-sha1.sig --digest-algo SHA1
sign ed25519 ed25519-text.sig --textmode
# Signed by two keys, of which the package only trusts one.
"${gpg[@]}" -u binstall-test-rsa3072 -u binstall-test-ed25519 --detach-sign -o two-signers.sig message

for key in ed25519 rsa3072 nistp256 nistp384 nistp521 subkey dsa-primary notation; do
    "${gpg[@]}" --verify "$key.sig" message
done

"${PYTHON:-python3}" generate_v6.py

# GnuPG has no post-quantum signing keys: make them with rPGP.
CARGO_TARGET_DIR="$GNUPGHOME/target" cargo run --quiet --manifest-path post-quantum/Cargo.toml -- message
rm -f post-quantum/Cargo.lock
