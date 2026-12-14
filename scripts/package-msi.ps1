#Requires -Version 7.0
<#
.SYNOPSIS
    Builds a per-user Windows x64 MSI installer for Basalt UI using WiX Toolset 3.11.

.DESCRIPTION
    Builds the release executable if needed and wraps it (plus READMEs and LICENSE)
    into `dist/basalt-ui-v<version>-windows-x64.msi`. The installer targets
    `%LOCALAPPDATA%\Programs\Basalt UI` (per-user, no admin rights) and adds a
    Start Menu shortcut; `profile/` and `data/` are created beside the executable
    on first launch.

    WiX binaries are downloaded to `%TEMP%` on first use unless `WIX_BIN` points
    at an existing directory containing `candle.exe` and `light.exe`.

    Local invocations default to development builds (`-dev.<n>` counter in
    gitignored `.dev-build.json`, and the file name carries that dev version);
    the MSI ProductVersion stays numeric `x.y.z`. Pass -Release for an official
    `x.y.z` build (clean working tree required; used by the release workflow).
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
$msiVersion = Get-BasaltWorkspaceVersion -RepoRoot $repoRoot
Write-Host "Packaging Basalt UI v$version (MSI)" -ForegroundColor Cyan

# --- 2. Release build -------------------------------------------------------
Write-Host 'Running cargo build --release -p basalt-app ...' -ForegroundColor Cyan
cargo build --release -p basalt-app
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed with exit code $LASTEXITCODE"
}

$metadataJson = cargo metadata --format-version 1 --no-deps
if ($LASTEXITCODE -ne 0) {
    throw "cargo metadata failed with exit code $LASTEXITCODE"
}
$targetDir = ($metadataJson | ConvertFrom-Json).target_directory
$exePath = Join-Path $targetDir 'release/basalt-ui.exe'
if (-not (Test-Path $exePath)) {
    throw "Release executable not found at $exePath"
}

# --- 3. Locate or download WiX Toolset 3.11 ---------------------------------
$wixBin = $env:WIX_BIN
if (-not $wixBin -or -not (Test-Path (Join-Path $wixBin 'candle.exe'))) {
    $wixRoot = Join-Path $env:TEMP 'basalt-ui-wix311'
    $wixBin = Join-Path $wixRoot 'bin'
    if (-not (Test-Path (Join-Path $wixBin 'candle.exe'))) {
        $zip = Join-Path $wixRoot 'wix311-binaries.zip'
        New-Item -ItemType Directory -Path $wixBin -Force | Out-Null
        Write-Host 'Downloading WiX Toolset 3.11 binaries...' -ForegroundColor Cyan
        Invoke-WebRequest -Uri 'https://github.com/wixtoolset/wix3/releases/download/wix3112rtm/wix311-binaries.zip' -OutFile $zip -UseBasicParsing
        Expand-Archive -Path $zip -DestinationPath $wixBin -Force
    }
}

# --- 4. Compile WiX source & link MSI ---------------------------------------
$objDir = Join-Path $repoRoot 'dist/msi-obj'
New-Item -ItemType Directory -Path $objDir -Force | Out-Null
$wxs = Join-Path $repoRoot 'packaging/basalt-ui.wxs'
$wixobj = Join-Path $objDir 'basalt-ui.wixobj'

& (Join-Path $wixBin 'candle.exe') -nologo -arch x64 "-dVersion=$msiVersion" "-dExePath=$exePath" "-dSourceDir=$repoRoot" -out $wixobj $wxs
if ($LASTEXITCODE -ne 0) {
    throw "candle failed with exit code $LASTEXITCODE"
}

$msiPath = Join-Path $repoRoot "dist/basalt-ui-v$version-windows-x64.msi"
& (Join-Path $wixBin 'light.exe') -nologo -out $msiPath $wixobj
if ($LASTEXITCODE -ne 0) {
    throw "light failed with exit code $LASTEXITCODE"
}

$hash = (Get-FileHash -Path $msiPath -Algorithm SHA256).Hash
$sizeMiB = [math]::Round((Get-Item $msiPath).Length / 1MB, 2)
Write-Host ''
Write-Host "MSI installer: $msiPath" -ForegroundColor Green
Write-Host "Size:          $sizeMiB MiB" -ForegroundColor Green
Write-Host "SHA-256:       $hash" -ForegroundColor Green
