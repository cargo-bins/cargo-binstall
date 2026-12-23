# Self-hosted macOS runner

GitHub's macOS runners are sometimes so short that jobs never start, which
blocks the merge queue. An Apple silicon Mac can run the five macOS jobs of
`ci.yml` instead: lint, cross-check and the release dry run's packages.

- `pick-macos` in `ci.yml` asks GitHub for idle runners. If both VMs are idle
  the jobs go to the Mac, else to `macos-latest`.
- The Mac runs two VMs (Apple's licence allows no more) with
  [Tart](https://tart.run). Each takes one job and is then deleted.
- Pull requests and real releases always use GitHub's runners.

If the Mac goes offline after `pick-macos` chose it, its jobs stay queued.
Queue the pull request again, or use "Re-run all jobs": "Re-run failed jobs"
doesn't run `pick-macos` again.

## Security

Anyone can open a pull request that changes `runs-on` to this runner, and no
check in a workflow can stop that. So:

- Require approval for workflow runs of **all external contributors**
  (organization or repository settings, Actions, General). Before approving,
  look at every change to `runs-on` in `.github/workflows`, also through a
  matrix or an expression: it is the only way for a pull request to get here.
- Give only cargo-binstall access to the runner group. In particular not
  cargo-quickinstall, whose builds run the build scripts of arbitrary crates.
- Use a Mac user account just for this, with no other keys or accounts in it,
  and block incoming connections in the Mac's firewall.

A job that does get in has a throwaway VM for two hours at most, with internet
access from the Mac's public IP address. Softnet blocks private IPv4 addresses
other than the Mac's own, hence the firewall.

Merge queue jobs bring `CI_TEST_GITHUB_TOKEN` and
`CI_RELEASE_TEST_GITHUB_TOKEN` to the Mac.

## Setup

On GitHub:

1. Create a runner group for the organization that allows public repositories
   and only cargo-binstall. Its ID is the last part of its settings page's URL.
   If the organization's plan has no runner groups, stop here: the default
   group would open the Mac to other repositories.
2. Create two GitHub Apps owned by the organization, without a webhook, and
   install them there. Their only permission is the organization permission
   "Self-hosted runners":
   - **probe**, read-only. In this repository, set the variable
     `MACOS_RUNNER_PROBE_CLIENT_ID` and the secret
     `MACOS_RUNNER_PROBE_PRIVATE_KEY`. Set the variable last, see below.
   - **host**, read and write. Its private key stays on the Mac.

On the Mac (macOS 26 or newer, for Softnet), in the dedicated account, with
automatic login as Tart needs an unlocked login keychain. That needs FileVault
off, so the host App's key is on an unencrypted disk.

```shell
brew install openai/tools/tart # also installs softnet
# Softnet needs root to create its network interface.
softnet="$(realpath "$(command -v softnet)")"
sudo chown root "$softnet" && sudo chmod u+s "$softnet"

mkdir -p -m 700 ~/.config/binstall-macos-runner
# Move the host App's private key there from Downloads, as private-key.pem, and:
cat > ~/.config/binstall-macos-runner/config <<EOF
CLIENT_ID=<the host App's client ID>
RUNNER_GROUP_ID=<the runner group's ID>
EOF

# In a checkout of this repository:
cd .github/macos-runner
./build-image.sh
for slot in 1 2; do
    plist=~/Library/LaunchAgents/binstall-macos-runner-$slot.plist
    sed "s|@SLOT@|$slot|g; s|@DIR@|$PWD|g; s|@HOME@|$HOME|g" launchd.plist > "$plist"
    launchctl bootstrap "gui/$(id -u)" "$plist"
done
```

Both runners should now be idle in the organization's settings. The logs are
in `~/Library/Logs`. While the merge queue is empty, set the variable
`MACOS_RUNNER_PROBE_CLIENT_ID`, which turns the runner on, and run the CI
workflow by hand (`workflow_dispatch`) to try it. Delete the variable if that
fails.

## Maintenance

- Turn it off: delete the variable `MACOS_RUNNER_PROBE_CLIENT_ID`.
- Stop the runners, after turning them off and letting running CI finish:
  `launchctl bootout "gui/$(id -u)/binstall-macos-runner-1"`, and `-2`.
- Update macOS, Homebrew and the Actions runner in the VMs about once a month:
  stop the runners, run `brew upgrade` and `./build-image.sh`, then start them
  again with `launchctl bootstrap` as above. An upgrade of Softnet needs its
  `chown` and `chmod` again.
