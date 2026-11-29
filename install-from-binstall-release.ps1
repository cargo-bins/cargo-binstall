$ProgressPreference = 'SilentlyContinue'
$ErrorActionPreference = "Stop"
$tmpdir = $Env:TEMP
$BINSTALL_VERSION = $Env:BINSTALL_VERSION
# Without a `version`, the action installs its own version, as in the shell
# script.
$checkout_version = $null
if (-not $BINSTALL_VERSION -and $Env:BINSTALL_ACTION_PATH) {
    $cargo_toml = Join-Path $Env:BINSTALL_ACTION_PATH "crates\bin\Cargo.toml"
    $match = if (Test-Path $cargo_toml) {
        Select-String -Path $cargo_toml -Pattern '^version = "([^"]*)"' | Select-Object -First 1
    }
    if ($match) {
        $checkout_version = $match.Matches[0].Groups[1].Value
    } else {
        Write-Host "::warning::Could not read the version from $cargo_toml, installing the latest release"
    }
}
if ($BINSTALL_VERSION -ceq 'latest') {
    # the latest release, not the action's own version
    $BINSTALL_VERSION = $null
} elseif ($BINSTALL_VERSION -and $BINSTALL_VERSION -notlike 'v*') {
    # prefix version with v
    $BINSTALL_VERSION = "v$BINSTALL_VERSION"
}
# Fetch binaries from `[..]/releases/latest/download/[..]` if _no_ version is
# given, otherwise from `[..]/releases/download/VERSION/[..]`. Note the shifted
# location of '/download'.
$base_url = if (-not $BINSTALL_VERSION) {
    "https://github.com/cargo-bins/cargo-binstall/releases/latest/download/"
} else {
    "https://github.com/cargo-bins/cargo-binstall/releases/download/$BINSTALL_VERSION/"
}

$proc_arch = [Environment]::GetEnvironmentVariable("PROCESSOR_ARCHITECTURE", [EnvironmentVariableTarget]::Machine)
if ($proc_arch -eq "AMD64") {
    $arch = "x86_64"
} elseif ($proc_arch -eq "ARM64") {
    $arch = "aarch64"
} else {
    throw "Unsupported Architecture: $proc_arch"
}

$asset = "cargo-binstall-$arch-pc-windows-msvc.zip"
$sw = [Diagnostics.Stopwatch]::StartNew()
# create temp with zip extension (or Expand will complain)
$zip = New-TemporaryFile | Rename-Item -NewName { $_ -replace 'tmp$', 'zip' } -PassThru
$downloaded_version = $null
if ($checkout_version) {
    try {
        Invoke-WebRequest -Uri "https://github.com/cargo-bins/cargo-binstall/releases/download/v$checkout_version/$asset" -OutFile $zip -UseBasicParsing
        $downloaded_version = $checkout_version
        Write-Verbose -Verbose -Message "Installing v$checkout_version, the version of the action's checkout"
    } catch {
        Write-Verbose -Verbose -Message "Could not download v$checkout_version, installing the latest release: $_"
    }
}
if (-not $downloaded_version) {
    try {
        Invoke-WebRequest -Uri "$base_url$asset" -OutFile $zip -UseBasicParsing
    } catch {
        throw "Failed to download: $_"
    }
    $downloaded_version = $BINSTALL_VERSION -replace '^v', ''
}

# See verify_attestation in install-from-binstall-release.sh.
$verify = if ($Env:BINSTALL_VERIFY_ATTESTATION) { $Env:BINSTALL_VERIFY_ATTESTATION } else { "false" }
if ($verify -cnotin "auto", "true", "false") {
    throw "BINSTALL_VERIFY_ATTESTATION must be auto, true or false, not '$verify'"
}
if ($verify -ne "false") {
    $reason = $null
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
        $reason = "gh (GitHub CLI) is not installed"
    } elseif ($Env:GITHUB_SERVER_URL -and $Env:GITHUB_SERVER_URL -ne "https://github.com") {
        $reason = "the job's token is for $Env:GITHUB_SERVER_URL, not github.com"
    } elseif ($downloaded_version -match '^(\d+)\.(\d+)' -and ([int]$Matches[1] -eq 0 -or ([int]$Matches[1] -eq 1 -and [int]$Matches[2] -lt 19))) {
        $reason = "v$downloaded_version predates attestations (v1.19.0)"
    }
    if ($reason) {
        if ($verify -eq "true") {
            throw "Cannot verify the attestation of cargo-binstall: $reason"
        }
        if ($Env:GITHUB_ACTIONS) {
            Write-Output "::warning::Not verifying the attestation of cargo-binstall: $reason"
        } else {
            Write-Warning "Not verifying the attestation of cargo-binstall: $reason"
        }
    } else {
        # Not part of the download time.
        $sw.Stop()
        # Only `gh` gets the action's token, see the shell script.
        $gh_token = $Env:GH_TOKEN
        if (-not $gh_token) {
            $Env:GH_TOKEN = $Env:BINSTALL_GH_TOKEN
        }
        $verified = $false
        try {
            gh attestation verify "$zip" --repo cargo-bins/cargo-binstall --signer-workflow cargo-bins/cargo-binstall/.github/workflows/release-cli.yml
            $verified = $LASTEXITCODE -eq 0
        } finally {
            $Env:GH_TOKEN = $gh_token
        }
        if (-not $verified) {
            throw "Failed to verify the attestation of cargo-binstall"
        }
        $sw.Start()
    }
}
$Env:BINSTALL_GH_TOKEN = $null

$zip | Expand-Archive -DestinationPath $tmpdir -Force
$sw.Stop()
Write-Verbose -Verbose -Message "Download: $($sw.Elapsed.Seconds) seconds"


$sw = [Diagnostics.Stopwatch]::StartNew()
$ps = Start-Process -PassThru -Wait "$tmpdir\cargo-binstall.exe" "--self-install"
if ($ps.ExitCode -ne 0) {
    $crate = if ($downloaded_version) { "cargo-binstall@$downloaded_version" } else { "cargo-binstall" }
    & "$tmpdir\cargo-binstall.exe" -y --force $crate
}
$zip | Remove-Item
$sw.Stop()
Write-Verbose -Verbose -Message "Installation: $($sw.Elapsed.Seconds) seconds"

$sw = [Diagnostics.Stopwatch]::StartNew()
$cargo_home = if ($Env:CARGO_HOME) { $Env:CARGO_HOME } else { "$HOME\.cargo" }
$cargo_bin = Join-Path $cargo_home "bin"
if ($Env:Path.ToLower() -split ";" -notcontains $cargo_bin.ToLower()) {
    if ($Env:CI -and $Env:GITHUB_PATH) {
        Add-Content -Path $Env:GITHUB_PATH -Value $cargo_bin
    } else {
        Write-Verbose -Verbose -Message "Your path is missing $cargo_bin, you might want to add it."
    }
}
$sw.Stop()
Write-Verbose -Verbose -Message "Path addition: $($sw.Elapsed.Seconds) seconds"
