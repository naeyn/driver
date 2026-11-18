# Capture a window of a running process to PNG (used to verify the shell visually).
# Usage: powershell -ExecutionPolicy Bypass -File shot.ps1 -ProcessId <pid> -Out <file.png> [-Mode print|screen]
param(
    [Parameter(Mandatory = $true)][int]$ProcessId,
    [Parameter(Mandatory = $true)][string]$Out,
    [string]$Mode = "print",
    [switch]$Foreground,
    # Capture this window instead of the process's largest one.
    [long]$Hwnd = 0
)

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Collections.Generic;
public static class ShotNative {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lParam);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
    [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hWnd, IntPtr hdc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out RECT r, int size);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    public static List<IntPtr> Find(uint target) {
        var list = new List<IntPtr>();
        EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p); if (p == target && IsWindowVisible(h)) list.Add(h); return true; }, IntPtr.Zero);
        return list;
    }
}
"@

$handles = [ShotNative]::Find([uint32]$ProcessId)
if ($handles.Count -eq 0) { Write-Error "no visible window for pid $ProcessId"; exit 1 }
# Pick the largest visible window of the process (or the one asked for).
$best = $null; $bestArea = 0; $bestRect = $null
if ($Hwnd -ne 0) { $handles = @([IntPtr]$Hwnd) }
foreach ($h in $handles) {
    $r = New-Object ShotNative+RECT
    [void][ShotNative]::DwmGetWindowAttribute($h, 9, [ref]$r, 16) # DWMWA_EXTENDED_FRAME_BOUNDS
    $area = ($r.Right - $r.Left) * ($r.Bottom - $r.Top)
    if ($area -gt $bestArea) { $best = $h; $bestArea = $area; $bestRect = $r }
}
if ($Foreground) { [void][ShotNative]::SetForegroundWindow($best); Start-Sleep -Milliseconds 300 }
$w = $bestRect.Right - $bestRect.Left; $hgt = $bestRect.Bottom - $bestRect.Top
$bmp = New-Object System.Drawing.Bitmap $w, $hgt
$g = [System.Drawing.Graphics]::FromImage($bmp)
if ($Mode -eq "screen") {
    $g.CopyFromScreen($bestRect.Left, $bestRect.Top, 0, 0, (New-Object System.Drawing.Size $w, $hgt))
} else {
    $wr = New-Object ShotNative+RECT
    [void][ShotNative]::GetWindowRect($best, [ref]$wr)
    $full = New-Object System.Drawing.Bitmap ($wr.Right - $wr.Left), ($wr.Bottom - $wr.Top)
    $fg = [System.Drawing.Graphics]::FromImage($full)
    $hdc = $fg.GetHdc()
    [void][ShotNative]::PrintWindow($best, $hdc, 2) # PW_RENDERFULLCONTENT
    $fg.ReleaseHdc($hdc); $fg.Dispose()
    $g.DrawImage($full, (New-Object System.Drawing.Rectangle 0, 0, $w, $hgt), ($bestRect.Left - $wr.Left), ($bestRect.Top - $wr.Top), $w, $hgt, [System.Drawing.GraphicsUnit]::Pixel)
    $full.Dispose()
}
$g.Dispose()
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
Write-Output "saved $Out ($w x $hgt)"
