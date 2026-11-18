<#
.SYNOPSIS
  Builds driver-core and the shell in release, gathers them in dist\ and starts the shell.

.DESCRIPTION
  dist\ holds driver-shell.exe, driver-core.exe and driverctl.exe side by side. The shell looks
  for driver-core next to its own executable first, so the release shell finds the release core
  without any environment variables.

  A core started from dist\ keeps running after the window closes (sessions continue). If it is
  running while you rebuild, its old executable is renamed aside (*.old) so the copy succeeds;
  the running core keeps using the old binary until it is stopped:
      dist\driverctl.exe call shutdown

.PARAMETER NoBuild   Skip the cargo builds; only copy and launch.
.PARAMETER NoLaunch  Build and copy only.
.PARAMETER Socket    Passed to the shell as --socket (an isolated core for this window).
.PARAMETER DataDir   Passed to the shell as --data-dir (where an isolated core keeps its data).

.EXAMPLE
  .\run.ps1
.EXAMPLE
  .\run.ps1 -Socket driver-test -DataDir $env:TEMP\driver-test
#>
param(
    [switch]$NoBuild,
    [switch]$NoLaunch,
    [string]$Socket,
    [string]$DataDir
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$dist = Join-Path $root 'dist'
$coreTarget = Join-Path $root 'target-core'
$shellTarget = Join-Path $root 'shell\target'

if (-not $NoBuild) {
    $saved = $env:CARGO_TARGET_DIR
    # cargo reports progress on stderr; Windows PowerShell 5.1 turns redirected stderr into
    # errors, which 'Stop' would make fatal. Exit codes are checked instead.
    $ErrorActionPreference = 'Continue'
    try {
        Write-Host '== building driver-core (release)'
        $env:CARGO_TARGET_DIR = $coreTarget
        cargo build --release --manifest-path (Join-Path $root 'Cargo.toml') -p driver-core
        if ($LASTEXITCODE -ne 0) { throw 'driver-core build failed' }

        Write-Host '== building driver-shell (release)'
        $env:CARGO_TARGET_DIR = $shellTarget
        cargo build --release --manifest-path (Join-Path $root 'shell\Cargo.toml')
        if ($LASTEXITCODE -ne 0) { throw 'driver-shell build failed' }
    }
    finally {
        $env:CARGO_TARGET_DIR = $saved
        $ErrorActionPreference = 'Stop'
    }
}

New-Item -ItemType Directory -Force $dist | Out-Null
# Leftovers from an earlier rename-aside, once nothing runs them any more.
Get-ChildItem $dist -Filter '*.old' -ErrorAction SilentlyContinue | ForEach-Object {
    try { Remove-Item $_.FullName -Force -ErrorAction Stop } catch {}
}

$files = @(
    @{ From = Join-Path $coreTarget 'release\driver-core.exe';  To = 'driver-core.exe' },
    @{ From = Join-Path $coreTarget 'release\driverctl.exe';    To = 'driverctl.exe' },
    @{ From = Join-Path $shellTarget 'release\driver-shell.exe'; To = 'driver-shell.exe' }
)
foreach ($f in $files) {
    if (-not (Test-Path $f.From)) { throw "missing $($f.From); run without -NoBuild" }
    $dest = Join-Path $dist $f.To
    try {
        Copy-Item $f.From $dest -Force -ErrorAction Stop
    }
    catch {
        # In use (a running core or shell from dist): Windows allows renaming a running
        # executable, so move it aside and copy the new one in its place.
        $old = "$dest.$([DateTime]::Now.ToString('yyyyMMddHHmmss')).old"
        Move-Item $dest $old -Force
        Copy-Item $f.From $dest -Force
        Write-Host "   $($f.To) was in use; the running copy keeps the old binary ($([IO.Path]::GetFileName($old)))"
    }
}
Write-Host "== dist ready: $dist"

if (-not $NoLaunch) {
    $shellArgs = @()
    if ($Socket) { $shellArgs += @('--socket', $Socket) }
    # Windows PowerShell 5.1 does not quote ArgumentList items itself.
    if ($DataDir) { $shellArgs += @('--data-dir', "`"$DataDir`"") }
    $exe = Join-Path $dist 'driver-shell.exe'
    if ($shellArgs.Count -gt 0) {
        Start-Process -FilePath $exe -ArgumentList $shellArgs -WorkingDirectory $dist
    }
    else {
        Start-Process -FilePath $exe -WorkingDirectory $dist
    }
}
