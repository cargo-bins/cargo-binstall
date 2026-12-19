#!/usr/bin/env bash

set -euxo pipefail

cat >> crates/bin/Cargo.toml <<TOML
[package.metadata.binstall.signing]
algorithm = "minisign"
pubkey = "$(tail -n1 minisign.pub)"

[package.metadata.binstall.overrides.'cfg(binstall_version_at_least = "1.30")'.signing]
algorithm = "minisign"
pubkey = "$(tail -n1 minisign2.pub)"
file = "{ url }.minisig2"
# Also require the provenance actions/attest makes in release-cli.yml.
# Binstall 1.30 ignores this key; 1.31 and newer check it.
github-attestations = true
TOML

cp minisign.pub minisign2.pub crates/bin/
