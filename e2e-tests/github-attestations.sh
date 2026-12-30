#!/bin/bash

set -euxo pipefail

root="$(mktemp -d 2>/dev/null || mktemp -d -t 'github-attestations')"
log="$root/log"

install() {
    "$1" binstall --force --no-confirm --root "$root" --strategies crate-meta-data \
        --manifest-path "$2" "${@:3}" cargo-binstall 2>&1 | tee "$log"
    return "${PIPESTATUS[0]}"
}

# cargo-binstall v1.28.0 has both GitHub's immutable release attestation and
# provenance from its release workflow.
install "$1" manifests/github-attestations-Cargo.toml
grep -F "Verified signature for package 'cargo-binstall': GitHub" "$log"

# Without a signing section, --only-signed falls back to GitHub attestations.
install "$1" manifests/github-attestations-unsigned-Cargo.toml --only-signed
grep -F "Verified signature for package 'cargo-binstall': GitHub" "$log"

# Without --only-signed, they are not looked up.
install "$1" manifests/github-attestations-unsigned-Cargo.toml
if grep -F "Verified signature" "$log"; then
    echo "GitHub attestations were checked without --only-signed"
    exit 1
fi

# A minisign signature can require GitHub attestations too: both are checked.
install "$1" manifests/github-attestations-minisign-Cargo.toml
grep -F "Verified signature for package 'cargo-binstall': " "$log" | grep -F ", GitHub"

# With "if-present", they are checked too since it has some.
sed 's/^github-attestations = true$/github-attestations = "if-present"/' \
    manifests/github-attestations-minisign-Cargo.toml >"$root/if-present-Cargo.toml"
grep -Fx 'github-attestations = "if-present"' "$root/if-present-Cargo.toml"
install "$1" "$root/if-present-Cargo.toml"
grep -F "Verified signature for package 'cargo-binstall': " "$log" | grep -F ", GitHub"

# v1.15.0 predates attestations.
mkdir "$root/v1.15.0"
sed 's/^version = "1.28.0"$/version = "1.15.0"/' manifests/github-attestations-Cargo.toml \
    >"$root/v1.15.0/Cargo.toml"
set +e
install "$1" "$root/v1.15.0/Cargo.toml"
exit_code="$?"
set -e

if [ "$exit_code" != 94 ]; then
    echo "Expected installing v1.15.0 to fail with exit code 94, got $exit_code"
    exit 1
fi
grep -F "cargo-bins/cargo-binstall has no GitHub attestation for this package" "$log"

# Its minisign signature verifies, but the attestation it requires is missing.
sed -e 's/^version = "1.28.0"$/version = "1.15.0"/' \
    -e 's|^pubkey = .*|pubkey = "RWTssFCuH4e6JA9JWlr8RprdVaBamPruG8AIQElsYvnwLW0ZRPmxY1OI"|' \
    manifests/github-attestations-minisign-Cargo.toml >"$root/v1.15.0/Cargo.toml"
set +e
install "$1" "$root/v1.15.0/Cargo.toml"
exit_code="$?"
set -e

if [ "$exit_code" != 94 ]; then
    echo "Expected installing v1.15.0 with minisign and attestations to fail with exit code 94, got $exit_code"
    exit 1
fi
grep -F "cargo-bins/cargo-binstall has no GitHub attestation for this package" "$log"

# With "if-present", only its signature is checked.
sed -i.bak 's/^github-attestations = true$/github-attestations = "if-present"/' \
    "$root/v1.15.0/Cargo.toml"
grep -Fx 'github-attestations = "if-present"' "$root/v1.15.0/Cargo.toml"
install "$1" "$root/v1.15.0/Cargo.toml"
grep -F "Verified signature for package 'cargo-binstall': " "$log"
if grep -F "Verified signature for package 'cargo-binstall': " "$log" | grep -F ", GitHub"; then
    echo "v1.15.0 has no GitHub attestation to verify"
    exit 1
fi

# A misspelled value refuses the package instead of being ignored.
sed -i.bak 's/^github-attestations = "if-present"$/github-attestations = "requried"/' \
    "$root/v1.15.0/Cargo.toml"
grep -Fx 'github-attestations = "requried"' "$root/v1.15.0/Cargo.toml"
set +e
install "$1" "$root/v1.15.0/Cargo.toml"
exit_code="$?"
set -e

if [ "$exit_code" != 94 ]; then
    echo "Expected a misspelled github-attestations to fail with exit code 94, got $exit_code"
    exit 1
fi
grep -F "setting is misspelled or from a newer Binstall" "$log"

# QuickInstall's packages need both too.
"$1" binstall --force --no-confirm --root "$root" --strategies quick-install \
    --targets x86_64-unknown-linux-musl b3sum@1.3.3 2>&1 | tee "$log"
grep -F "Verified signature for package 'b3sum-1.3.3-" "$log" | grep -F ", GitHub attestation by"
