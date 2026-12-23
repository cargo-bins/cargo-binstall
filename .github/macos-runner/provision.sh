#!/bin/bash
# Runs inside the VM (see build-image.sh): adds what GitHub's macOS image has
# and Cirrus Labs' image lacks.
set -euxo pipefail

# p7zip: `7z` for the release packages. python: the e2e tests need 3.10,
# newer than Apple's python3.
brew install p7zip python

curl --proto '=https' --tlsv1.2 -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
# shellcheck disable=SC2016
echo '. "$HOME/.cargo/env"' >> ~/.zprofile

# just-setup copies GNU make to /usr/local/bin without sudo.
sudo mkdir -p /usr/local/bin
sudo chown "$(id -un)" /usr/local/bin

# How much room the jobs get.
df -h /
