#Requires -Version 7.0
<#
.SYNOPSIS
    Builds Basalt UI in release mode and produces a Windows x64 portable ZIP.

.DESCRIPTION
    The portable archive intentionally contains ONLY the executable and READMEs.
    It must never include `profile/` or `data/` so that in-place overwrite
    upgrades always preserve the user's configuration and downloaded models.

    Local invocations default to development builds: they increment the
    gitignored `.dev-build.json` counter and package
    `basalt-ui-v<version>-dev.<n>-windows-x64-portable.zip`. Pass -Release for
    an official `x.y.z` build (clean working tree required; used by the release
    workflow).
#>

param(
    [switch]$Release
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $repoRoot
. (Join-Path $PSScriptRoot 'dev-version.ps1')

# --- 1. Resolve build version (official with -Release, otherwise -dev.<n>) ---
$version = Resolve-BasaltBuildVersion -RepoRoot $repoRoot -Release:$Release
Write-Host "Packaging Basalt UI v$version" -ForegroundColor Cyan

# --- 2. Release build -------------------------------------------------------
Write-Host 'Running cargo build --release -p basalt-app ...' -ForegroundColor Cyan
cargo build --release -p basalt-app
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed with exit code $LASTEXITCODE"
}

# --- 3. Resolve target directory via cargo metadata -------------------------
$metadataJson = cargo metadata --format-version 1 --no-deps
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed with exit code $LASTEXITCODE"
}
$targetDir = ($metadataJson | ConvertFrom-Json).target_directory
$exePath = Join-Path $targetDir 'release/basalt-ui.exe'
if (-not (Test-Path $exePath)) {
    throw "Release executable not found at $exePath"
}

# --- 4. Stage portable contents --------------------------------------------
$distDir = Join-Path $repoRoot 'dist'
$stagingDir = Join-Path $distDir 'staging'

if (Test-Path $stagingDir) {
    Remove-Item -Path $stagingDir -Recurse -Force
}
New-Item -ItemType Directory -Path $stagingDir | Out-Null

Copy-Item -Path $exePath -Destination $stagingDir -Force

foreach ($doc in @('README.md', 'README.zh-CN.md')) {
    $docPath = Join-Path $repoRoot $doc
    if (Test-Path $docPath) {
        Copy-Item -Path $docPath -Destination $stagingDir -Force
    } else {
        Write-Warning "Optional doc missing: $docPath"
    }
}

# --- 5. Assert no user state leaks into the portable archive ----------------
foreach ($forbidden in @('profile', 'data')) {
    $forbiddenPath = Join-Path $stagingDir $forbidden
    if (Test-Path $forbiddenPath) {
        throw "Refusing to package: '$forbidden' found in staging. Portable archives must never contain user profile or downloaded data."
    }
}
Write-Host 'Staging verified: no profile/ or data/ present.' -ForegroundColor Green

# --- 6. Compress + hash -----------------------------------------------------
$zipName = "basalt-ui-v$version-windows-x64-portable.zip"
$zipPath = Join-Path $distDir $zipName

if (Test-Path $zipPath) {
    Remove-Item -Path $zipPath -Force
}
Compress-Archive -Path (Join-Path $stagingDir '*') -DestinationPath $zipPath -Force

$hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash
$sizeMiB = [math]::Round((Get-Item $zipPath).Length / 1MB, 2)

Write-Host ''
Write-Host "Portable archive: $zipPath" -ForegroundColor Green
Write-Host "Size:             $sizeMiB MiB" -ForegroundColor Green
Write-Host "SHA-256:          $hash" -ForegroundColor Green