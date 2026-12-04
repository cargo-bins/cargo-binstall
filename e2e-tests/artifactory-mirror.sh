#!/bin/bash

# `--mirror` through a generic remote repository of github.com in a real
# Artifactory, which the `artifactory-mirror` job of ci.yml starts in docker
# as `artifactory`, so this isn't part of `just e2e-tests`.

set -euxo pipefail

unset CARGO_INSTALL_ROOT GITHUB_TOKEN GH_TOKEN

bin="$1"
art=http://localhost:8082/artifactory
# The default admin of a throwaway container.
user='admin'
password='password'

# The REST API that creates repositories is in Artifactory Pro only.
curl -sSf -u "$user:$password" -X PATCH "$art/api/system/configuration" \
    -H 'Content-Type: application/yaml' \
    --data-binary $'remoteRepositories:\n  github:\n    type: generic\n    url: https://github.com\n'

mirror="https://github.com/=$art/github/"
asset=BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-musl.tar.gz

install() {
    root="$(mktemp -d)"
    # Anything but crates.io and the mirror goes to a closed port: ripgrep
    # can only be installed from its release on github.com through the mirror.
    HTTPS_PROXY=http://127.0.0.1:9 NO_PROXY=localhost,index.crates.io,static.crates.io \
        "$bin" binstall --no-confirm --allow-insecure-http --root "$root" \
        --strategies crate-meta-data --targets x86_64-unknown-linux-musl \
        "$@" ripgrep@14.1.1
    "$root/bin/rg" --version
}

# Anonymous access is off: no credentials, no install, and Artifactory said
# why, rather than binstall giving up on its own, e.g. on a timeout.
if install --mirror "$mirror"; then
    echo "Installed without credentials for the mirror"
    exit 1
fi
unauthorized() {
    docker exec artifactory cat /var/opt/jfrog/artifactory/log/artifactory-request.log |
        awk -F'|' '$7 == 401 && /cargo-binstall/ { n++ } END { exit !n }'
}
# The log is written a little later.
for _ in $(seq 10); do unauthorized && break; sleep 1; done
unauthorized

# Credentials in the url.
install --mirror "${mirror/:\/\/localhost/://$user:$password@localhost}"
# Downloaded by Artifactory. A HEAD of the page of the repository used to make
# it store `BurntSushi/ripgrep` as a file, after which everything under it was
# a 400.
curl -sSf -u "$user:$password" "$art/api/storage/github-cache/$asset"

# Credentials in netrc.
netrc="$(mktemp)"
printf 'machine localhost login %s password %s\n' "$user" "$password" >"$netrc"
NETRC="$netrc" install --mirror "$mirror"
