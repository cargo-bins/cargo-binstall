#!/bin/bash
# Runs one CI job in a throwaway macOS VM, then deletes the VM. launchd runs
# it again whenever it exits (see launchd.plist), once per slot (1 and 2).
#
# usage: run-vm.sh SLOT
set -euo pipefail

vm="binstall-macos-$1"
config_dir="${BINSTALL_MACOS_RUNNER_CONFIG:-$HOME/.config/binstall-macos-runner}"
api="${GITHUB_API_URL:-https://api.github.com}"
org=cargo-bins

# CLIENT_ID and RUNNER_GROUP_ID
# shellcheck source=/dev/null
source "$config_dir/config"

# github_api TOKEN METHOD PATH [BODY]. The token goes through a file
# descriptor, as other users can read arguments with ps.
github_api() {
    curl -fsS --retry 3 --max-time 60 -X "$2" "$api$3" \
        -H @<(printf 'Authorization: Bearer %s\n' "$1") \
        -H 'Accept: application/vnd.github+json' \
        ${4:+-d "$4"}
}

base64url() { openssl base64 -A | tr '+/' '-_' | tr -d =; }

installation_token() {
    local now unsigned jwt id
    now="$(date +%s)"
    unsigned="$(printf '{"alg":"RS256","typ":"JWT"}' | base64url).$(
        printf '{"iat":%d,"exp":%d,"iss":"%s"}' $((now - 60)) $((now + 300)) "$CLIENT_ID" | base64url)"
    jwt="$unsigned.$(printf %s "$unsigned" | openssl dgst -sha256 -sign "$config_dir/private-key.pem" -binary | base64url)"
    id="$(github_api "$jwt" GET "/orgs/$org/installation" | jq -er .id)" || return
    github_api "$jwt" POST "/app/installations/$id/access_tokens" \
        '{"permissions":{"organization_self_hosted_runners":"write"}}' | jq -er .token
}

delete_vm() {
    tart stop --timeout 5 "$vm" 2>/dev/null || true
    tart delete "$vm" 2>/dev/null || true
}

# Left over if the Mac lost power or launchd killed the last run.
delete_vm
# shellcheck disable=SC2046
trap 'delete_vm; kill $(jobs -p) 2>/dev/null || true' EXIT

tart clone binstall-macos "$vm"
# Softnet keeps the VM off the local network and away from the other VM.
# The disk is thrown away, so it needn't be synced.
tart run --no-graphics --no-audio --no-clipboard --net-softnet \
    --root-disk-opts=sync=none "$vm" &

booted=
for _ in {1..60}; do
    if tart exec "$vm" true 2>/dev/null; then booted=1; break; fi
    sleep 2
done
if [ -z "$booted" ]; then echo "$vm did not boot" >&2; exit 1; fi

# A just-in-time runner takes one job at most, and its configuration is the
# only credential that enters the VM.
token="$(installation_token)"
jit_config="$(github_api "$token" POST "/orgs/$org/actions/runners/generate-jitconfig" "$(
    jq -n --arg name "$vm-$(date +%s)" --argjson group "$RUNNER_GROUP_ID" \
        '{name: $name, runner_group_id: $group, labels: ["binstall-macos"]}')" | jq -er .encoded_jit_config)"

# A job can keep `tart exec` from returning, so stop the VM an hour after the
# runner says (in these words) that it has a job, which is before the job can
# do anything. What comes after that may be the job's own output, so drop it.
# A login shell, for Homebrew's and rustup's PATH.
{
    while IFS= read -r line; do
        printf '%s\n' "$line"
        if [[ "$line" == *": Running job: "* ]]; then
            (sleep 3600; tart stop "$vm") &
            break
        fi
    done
    cat > /dev/null
} < <(
    # shellcheck disable=SC2016
    printf '%s\n' "$jit_config" | tart exec -i "$vm" /bin/zsh -lc \
        'read -r config && cd ~/actions-runner && exec ./run.sh --jitconfig "$config"' 2>&1
)
