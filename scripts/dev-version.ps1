#Requires -Version 7.0
<#
.SYNOPSIS
    Shared build-version helpers for Basalt UI scripts.

.DESCRIPTION
    Dot-source this file and call:
      Get-BasaltWorkspaceVersion -RepoRoot <path>
      Resolve-BasaltBuildVersion -RepoRoot <path> [-Release]

    -Release returns the official Cargo version (x.y.z), clears
    BASALT_UI_BUILD_VERSION, and requires a clean git working tree.
    Development builds increment the gitignored .dev-build.json counter for the
    current Cargo version (resets to 1 when the Cargo version changes), return
    "<x.y.z>-dev.<n>", and export BASALT_UI_BUILD_VERSION for crates/app/build.rs.
#>

function Get-BasaltWorkspaceVersion {
    param([Parameter(Mandatory)][string]$RepoRoot)

    $cargoToml = Join-Path $RepoRoot 'Cargo.toml'
    if (-not (Test-Path $cargoToml)) {
        throw "Cargo.toml not found at $cargoToml"
    }
    $version = $null
    $inWorkspacePackage = $false
    foreach ($line in Get-Content -Path $cargoToml) {
        $trimmed = $line.Trim()
        if ($trimmed -match '^\[workspace\.package\]') {
            $inWorkspacePackage = $true
            continue
        }
        if ($trimmed -match '^\[') {
            $inWorkspacePackage = $false
            continue
        }
        if ($inWorkspacePackage -and $trimmed -match '^version\s*=\s*"([^"]+)"') {
            $version = $Matches[1]
            break
        }
    }
    if (-not $version) {
        throw 'Could not read version from [workspace.package] in Cargo.toml'
    }
    return $version
}

function Resolve-BasaltBuildVersion {
    param(
        [Parameter(Mandatory)][string]$RepoRoot,
        [switch]$Release
    )

    $base = Get-BasaltWorkspaceVersion -RepoRoot $RepoRoot
    if ($Release) {
        $status = git -C $RepoRoot status --porcelain
        if ($LASTEXITCODE -ne 0) {
            throw 'Unable to check git working tree state'
        }
        if ($status) {
            throw 'Release builds require a clean git working tree (commit or stash changes first).'
        }
        Remove-Item Env:BASALT_UI_BUILD_VERSION -ErrorAction SilentlyContinue
        return $base
    }

    $statePath = Join-Path $RepoRoot '.dev-build.json'
    $build = 0
    if (Test-Path -LiteralPath $statePath) {
        try {
            $state = Get-Content -LiteralPath $statePath -Raw | ConvertFrom-Json
            if ($state.base -eq $base -and $null -ne $state.build) {
                $build = [int]$state.build
            }
        } catch {
            Write-Warning "Ignoring invalid $statePath (resetting dev build counter)."
        }
    }
    $build += 1
    $state = [ordered]@{ base = $base; build = $build }
    [IO.File]::WriteAllText($statePath, (($state | ConvertTo-Json) + "`n"), (New-Object System.Text.UTF8Encoding($false)))
    $devVersion = "$base-dev.$build"
    $env:BASALT_UI_BUILD_VERSION = $devVersion
    return $devVersion
}
