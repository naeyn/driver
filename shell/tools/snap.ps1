# Launch the shell with arguments, wait, capture its window to PNG, then close it.
# Usage: powershell -ExecutionPolicy Bypass -File snap.ps1 -Exe <driver-shell.exe> -Out <png> [-Wait 3] [-ArgList "--view board --theme dark"]
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Out,
    [double]$Wait = 3,
    [string]$ArgList = "",
    [string]$Mode = "print",
    [switch]$Keep
)
$psi = @{ FilePath = $Exe; PassThru = $true; WorkingDirectory = (Split-Path $Exe) }
if ($ArgList -ne "") { $psi.ArgumentList = $ArgList }
$p = Start-Process @psi -RedirectStandardError "$Out.log"
Start-Sleep -Milliseconds ([int]($Wait * 1000))
& "$PSScriptRoot\shot.ps1" -ProcessId $p.Id -Out $Out -Mode $Mode
if (-not $Keep) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
else { Write-Output "pid=$($p.Id)" }
