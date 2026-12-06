#!/bin/bash

# `--mirror` through a generic remote repository of github.com in a real
# Artifactory, which the `artifactory-mirror` job of ci.yml starts in docker
# as `artifactory`, so this isn't part of `just e2e-tests`.

set -euxo pipefail

unset CARGO_INSTALL_ROOT GITHUB_TOKEN GH_TOKEN NETRC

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

# Artifactory's log of requests, written a little after each:
# date|trace|ip|user|method|path|status|...|user agent
log=/var/opt/jfrog/artifactory/log/artifactory-request.log
mark() {
    lines="$(docker exec artifactory sh -c "wc -l <$log")"
}
# Whether a request since the last `mark` matches the awk condition `$1`,
# waiting up to 30s for it to be logged.
logged_since_mark() {
    for _ in $(seq 30); do
        docker exec artifactory sh -c "tail -n +$((lines + 1)) $log" |
            awk -F'|' -v user="$user" -v path="/github/$asset" \
                "$1 { n++ } END { exit !n }" && return
        sleep 1
    done
    return 1
}

# Downloaded by Artifactory for `user`, i.e. binstall sent the credentials. A
# HEAD of the page of the repository used to make it store
# `BurntSushi/ripgrep` as a file, after which everything under it was a 400.
downloaded_with_credentials() {
    # shellcheck disable=SC2016 # an awk condition
    logged_since_mark '$4 == user && $5 == "GET" && $6 == path && $7 == 200'
}

# Fails, saying that the mirror answered 401 and why, rather than giving up
# on its own, e.g. on the resolution timeout.
fails_with_401() {
    if output="$(install "$@" 2>&1)"; then
        echo "$output"
        echo "Installed though the mirror answered 401"
        exit 1
    fi
    echo "$output"
    grep -F 'the mirror answered 401 Unauthorized' <<<"$output"
}

# Anonymous access is off: no credentials, no install, and Artifactory said
# why.
mark
fails_with_401 --mirror "$mirror"
grep -F 'it needs credentials' <<<"$output"
# shellcheck disable=SC2016 # an awk condition
logged_since_mark '$7 == 401 && /cargo-binstall/'

# Credentials in the url.
mark
install --mirror "${mirror/:\/\/localhost/://$user:$password@localhost}"
downloaded_with_credentials
curl -sSf -u "$user:$password" "$art/api/storage/github-cache/$asset"

# Credentials in ~/.netrc, where curl and git look too.
home="$(mktemp -d)"
printf 'machine localhost login %s password %s\n' "$user" "$password" >"$home/.netrc"
chmod 600 "$home/.netrc"
mark
HOME="$home" install --mirror "$mirror"
downloaded_with_credentials

# The token of a cargo registry on the same host, in credentials.toml, as
# cargo finds it. Cargo sends it as is, and Artifactory takes basic auth too.
cat >>"$CARGO_HOME/config.toml" <<TOML
[registries.artifactory]
index = "sparse+$art/api/cargo/cargo/index/"
TOML
cat >"$CARGO_HOME/credentials.toml" <<TOML
[registries.artifactory]
token = "Basic $(printf '%s:%s' "$user" "$password" | base64)"
TOML
mark
install --mirror "$mirror"
downloaded_with_credentials

# A wrong password, last: Artifactory may block the user for a while after.
fails_with_401 --mirror "${mirror/:\/\/localhost/://$user:wrong-password@localhost}"
grep -F 'it rejected the credentials sent to it' <<<"$output"
