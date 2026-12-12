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
TOML

cp minisign.pub minisign2.pub crates/bin/
