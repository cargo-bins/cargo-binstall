#!/bin/bash
# Builds the VM image `binstall-macos` that run-vm.sh clones for every job,
# from Cirrus Labs' image, which has Homebrew, Rosetta and the Actions runner.
# macOS runs two VMs at most, so stop the runners first (see README.md).
set -euo pipefail

base=ghcr.io/cirruslabs/macos-tahoe-base:latest
new=binstall-macos-new

tart pull "$base"
tart delete "$new" 2>/dev/null || true
tart clone "$base" "$new"
# Half of the Mac for each VM, less 4 GB for macOS itself.
tart set "$new" --cpu "$(($(sysctl -n hw.ncpu) / 2))" \
    --memory "$((($(sysctl -n hw.memsize) / 1024 / 1024 - 4096) / 2))"

tart run --no-graphics --no-audio --no-clipboard --net-softnet "$new" &
trap 'tart stop "$new" 2>/dev/null || true' EXIT
booted=
for _ in {1..60}; do
    if tart exec "$new" true 2>/dev/null; then booted=1; break; fi
    sleep 2
done
if [ -z "$booted" ]; then echo "$new did not boot" >&2; exit 1; fi

tart exec -i "$new" /bin/zsh -lc 'exec bash -s' < "$(dirname "$0")/provision.sh"
# Shut down cleanly, so that everything is on the disk.
tart exec "$new" sudo shutdown -h now || true
wait || true

tart delete binstall-macos 2>/dev/null || true
tart rename "$new" binstall-macos
