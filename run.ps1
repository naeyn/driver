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
  or quit from the app with the power button (Ctrl+Shift+Q), or run .\run.ps1 -Stop.

.PARAMETER NoBuild   Skip the cargo builds; only copy and launch.
.PARAMETER NoLaunch  Build and copy only.
.PARAMETER Socket    Passed to the shell as --socket (an isolated core for this window).
.PARAMETER DataDir   Passed to the shell as --data-dir (where an isolated core keeps its data).
.PARAMETER Shortcuts Also create "Agentic Driver" shortcuts (Desktop and Start Menu) to dist\driver-shell.exe,
                     and "Stop Agentic Driver" (Start Menu) that runs -Stop.
.PARAMETER Stop      Close Driver completely: the shell windows, then the core (sessions detach and
                     resume with the next start). Nothing is built or launched.

.EXAMPLE
  .\run.ps1
.EXAMPLE
  .\run.ps1 -NoBuild -NoLaunch -Shortcuts
.EXAMPLE
  .\run.ps1 -Stop
.EXAMPLE
  .\run.ps1 -Socket driver-test -DataDir $env:TEMP\driver-test
#>
param(
    [switch]$NoBuild,
    [switch]$NoLaunch,
    [string]$Socket,
    [string]$DataDir,
    [switch]$Shortcuts,
    [switch]$Stop
)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$dist = Join-Path $root 'dist'

if ($Stop) {
    # Windows first: a running shell would start a new core as soon as the old one is gone.
    $shells = @(Get-Process driver-shell -ErrorAction SilentlyContinue)
    foreach ($p in $shells) { [void]$p.CloseMainWindow() }
    foreach ($p in $shells) {
        if (-not $p.WaitForExit(5000)) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
    $cores = @(Get-Process driver-core -ErrorAction SilentlyContinue)
    if ($cores.Count -gt 0) {
        $ctl = Join-Path $dist 'driverctl.exe'
        if (Test-Path $ctl) {
            $ErrorActionPreference = 'Continue'
            & $ctl call shutdown *> $null
            $ErrorActionPreference = 'Stop'
        }
        # shutdown detaches sessions first; give it time before forcing.
        foreach ($p in $cores) {
            if (-not $p.WaitForExit(10000)) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
        }
    }
    Write-Host "== stopped $($shells.Count) window(s) and $($cores.Count) core(s)"
    return
}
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

if ($Shortcuts) {
    $wsh = New-Object -ComObject WScript.Shell
    $exe = Join-Path $dist 'driver-shell.exe'
    $menu = Join-Path ([Environment]::GetFolderPath('Programs')) 'Agentic Driver'
    New-Item -ItemType Directory -Force $menu | Out-Null
    function New-DriverShortcut([string]$Path, [string]$Target, [string]$Arguments, [string]$Icon, [string]$Description, [int]$Style) {
        $l = $wsh.CreateShortcut($Path)
        $l.TargetPath = $Target
        $l.Arguments = $Arguments
        $l.WorkingDirectory = $dist
        $l.IconLocation = $Icon
        $l.Description = $Description
        $l.WindowStyle = $Style
        $l.Save()
    }
    $desc = 'Agentic Driver (connects to the running core, or starts one)'
    New-DriverShortcut (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Agentic Driver.lnk') $exe '' "$exe,0" $desc 1
    New-DriverShortcut (Join-Path $menu 'Agentic Driver.lnk') $exe '' "$exe,0" $desc 1
    # Hidden PowerShell running -Stop; shell32 icon 27 is the power symbol.
    $stopArgs = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$(Join-Path $root 'run.ps1')`" -Stop"
    New-DriverShortcut (Join-Path $menu 'Stop Agentic Driver.lnk') 'powershell.exe' $stopArgs `
        "$env:SystemRoot\System32\shell32.dll,27" 'Close the Driver windows and stop the core' 7
    Write-Host "== shortcuts: Desktop > Agentic Driver; Start Menu > Agentic Driver (start and stop)"
}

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
