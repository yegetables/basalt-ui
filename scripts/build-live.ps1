#Requires -Version 7.0
<#
.SYNOPSIS
    Builds a standalone release basalt-ui.exe into dist/live/ with safe in-place
    hot-swap when an older basalt-ui.exe is currently running on Windows.

.DESCRIPTION
    Local development builds automatically stamp and increment the version
    `<Cargo version>-dev.<n>` (counter in gitignored `.dev-build.json`) so the
    Settings About card identifies each build. Pass -Release for an official
    `x.y.z` build (requires a clean working tree; no dev counter increment).

    Windows locks running .exe files against overwrite/delete, but NTFS allows
    renaming a running executable in the same directory. This script:
      1. Builds `cargo build --release -p basalt-app` (never touching dist/live/).
      2. Cleans up any previously retired `basalt-ui.old.*.exe` files that are no
         longer running.
      3. Copies the new executable to `dist/live/basalt-ui.exe`. If the current
         `basalt-ui.exe` is running, it is atomically renamed to
         `basalt-ui.old.<timestamp>.exe` first so the running app (and its
         Basalt engine) stays completely undisturbed, while the next launch of
         `dist/live/basalt-ui.exe` uses the new build and preserves sibling
         `profile/` and `data/`.
#>

param(
    [switch]$Release
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'dev-version.ps1')
$LiveDir = Join-Path $RepoRoot 'dist\live'
$LiveExe = Join-Path $LiveDir 'basalt-ui.exe'

Push-Location $RepoRoot
try {
    $buildVersion = Resolve-BasaltBuildVersion -RepoRoot $RepoRoot -Release:$Release
    $buildKind = if ($Release) { 'release' } else { 'dev' }
    Write-Host "[build-live] Building basalt-ui.exe ($buildKind v$buildVersion)..."
    cargo build --release -p basalt-app
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }

    # Resolve the actual target directory (supports custom CARGO_TARGET_DIR / huacnlee cargo).
    $metaJson = cargo metadata --no-deps --format-version 1
    $targetDir = ($metaJson | ConvertFrom-Json).target_directory
    $builtExe = Join-Path $targetDir 'release\basalt-ui.exe'
    if (-not (Test-Path -LiteralPath $builtExe)) {
        throw "Built executable not found at $builtExe"
    }

    New-Item -ItemType Directory -Path $LiveDir -Force | Out-Null

    # Sweep retired .old.*.exe binaries that have since exited.
    Get-ChildItem -Path $LiveDir -Filter 'basalt-ui.old.*.exe' -ErrorAction SilentlyContinue | ForEach-Object {
        try {
            Remove-Item -LiteralPath $_.FullName -Force -ErrorAction Stop
            Write-Host "[build-live] Cleaned retired $($_.Name)"
        } catch {
            # Still running; keep until the user closes it.
        }
    }

    # Hot-swap: if dist/live/basalt-ui.exe is locked by a running instance, rename it aside.
    $swapped = $false
    if (Test-Path -LiteralPath $LiveExe) {
        try {
            Copy-Item -LiteralPath $builtExe -Destination $LiveExe -Force -ErrorAction Stop
        } catch {
            $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
            $retired = Join-Path $LiveDir "basalt-ui.old.$stamp.exe"
            Move-Item -LiteralPath $LiveExe -Destination $retired -Force
            Copy-Item -LiteralPath $builtExe -Destination $LiveExe -Force
            $swapped = $true
            Write-Host "[build-live] Running instance moved aside to $(Split-Path -Leaf $retired)"
        }
    } else {
        Copy-Item -LiteralPath $builtExe -Destination $LiveExe -Force
    }

    $sizeMb = [Math]::Round((Get-Item -LiteralPath $LiveExe).Length / 1MB, 2)
    Write-Host "[build-live] Ready: $LiveExe ($sizeMb MB)"
    if ($swapped) {
        Write-Host '[build-live] Your running old window is unaffected; close & relaunch basalt-ui.exe whenever you want the new build.'
    }
} finally {
    Pop-Location
}
