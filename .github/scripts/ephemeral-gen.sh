#!/usr/bin/env bash

set -euxo pipefail

# Two keypairs: Ed25519 for binstall <= 1.29, which can't verify Minisign 2,
# and post-quantum SLH-DSA (Minisign 2) for 1.30 and newer. ephemeral-crate.sh
# puts the second one behind `cfg(binstall_version_at_least = "1.30")`.
# `-E` needs rsign2 0.7+ (older versions reject it); release-cli.yml installs the latest.
rsign generate -E -f -W -p minisign.pub -s minisign.key
rsign generate -f -W -p minisign2.pub -s minisign2.key

# Fail the release if a key is not of the expected kind
# (Ed25519 public keys start with RW, SLH-DSA ones with U0).
[[ "$(tail -n1 minisign.pub)" == RW* ]]
[[ "$(tail -n1 minisign2.pub)" == U0* ]]

set +x
echo "::add-mask::$(tail -n1 minisign.key)"
echo "::add-mask::$(tail -n1 minisign2.key)"
set -x
