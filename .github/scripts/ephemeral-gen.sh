#!/usr/bin/env bash

set -euxo pipefail

# rsign2 0.7+ defaults to SLH-DSA (Minisign 2), which binstall <= 1.29 cannot
# verify, so keep Ed25519 until releases that can verify it are widespread.
# `-E` needs rsign2 0.7+ (older versions reject it); release-cli.yml installs the latest.
rsign generate -E -f -W -p minisign.pub -s minisign.key

# Fail the release if the key is not Ed25519 (SLH-DSA public keys start with U0).
[[ "$(tail -n1 minisign.pub)" == RW* ]]

set +x
echo "::add-mask::$(tail -n1 minisign.key)"
set -x
