# Launch the shell, drive it with real input (keys, text, clicks), take screenshots along the way,
# then close it. Used to verify interactive behaviour, not just first frames.
#
# Usage: powershell -ExecutionPolicy Bypass -File drive.ps1 -Exe <driver-shell.exe> -OutDir <dir>
#          -ArgList "--no-live --view review:cs-4" -Steps "wait:3000;keys:%c;type:hello;keys:{ENTER};shot:after"
#
# Steps (separated by ';;' or ';'):
#   wait:<ms>              sleep
#   keys:<SendKeys>        SendKeys syntax: ^ ctrl, % alt, + shift, {ENTER}, {ESC}, {DOWN}, ...
#   type:<text>            literal text (special SendKeys characters are escaped)
#   vk:<mods>,<hex>        raw virtual key with modifiers, e.g. vk:ctrl,C0 or vk:ctrl+shift,C0
#   click:<x>,<y>          left click at screenshot coordinates (window frame relative)
#   dclick:<x>,<y>         double click
#   rclick:<x>,<y>         right click
#   drag:<x1>,<y1>,<x2>,<y2>  press, move in steps, release
#   wheel:<x>,<y>,<delta>  mouse wheel (120 = one notch up, -120 down)
#   move:<x>,<y>           move the pointer (hover)
#   resize:<w>,<h>         resize the window (outer size in pixels)
#   fgkeys:<SendKeys> / fgtype:<text>  like keys/type, sent to the focused window (native dialogs)
#   shot:<name>            save <OutDir>\<name>.png
#   screen:<name>          like shot, but copied from the screen (shows native dialogs on top)
#   mem:<label>            append working set / private bytes / CPU time / GPU memory to <OutDir>\mem.txt
#   close                  ask the window to close (WM_CLOSE, like the title bar button)
#   target:<title text>    later steps act on the window whose title contains the text (e.g. a
#                          pop-out panel window); 'target:' alone returns to the main window
#
# Posted input (window messages to the shell's window only): works while another window is in
# the foreground, never moves the pointer and can never land in another application.
#   pclick:<x>,<y>         left click            prclick:<x>,<y>   right click
#   pdclick:<x>,<y>        double click          pmove:<x>,<y>     hover
#   pwheel:<x>,<y>,<delta> wheel                 ptype:<text>      characters (WM_CHAR)
#   pkey:<key>[,<mods>]    key press: enter esc tab back del up down left right home end pgup
#                          pgdn space f1..f12, a letter/digit, or a hex vk (0xC0); mods ctrl+shift+alt
#   pdrag:<x1>,<y1>,<x2>,<y2>  press, move, release
# Use ';;' as the separator when a step contains ';'.
#
# -AttachPid <pid> drives an already running shell instead of starting one (and never closes it
# unless a 'close' step says so); -Keep leaves a started shell running and prints its pid.
param(
    [string]$Exe,
    [int]$AttachPid = 0,
    [Parameter(Mandatory = $true)][string]$OutDir,
    [string]$ArgList = "",
    [Parameter(Mandatory = $true)][string]$Steps,
    [switch]$Keep
)
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class DriveNative {
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint f, int dx, int dy, int data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h, int x, int y, int w, int hh, bool repaint);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr hwnd, int attr, out RECT r, int size);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint msg, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool ScreenToClient(IntPtr h, ref POINT p);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32.dll")] public static extern bool GetKeyboardState(byte[] s);
    [DllImport("user32.dll")] public static extern bool SetKeyboardState(byte[] s);
    [DllImport("user32.dll")] public static extern uint MapVirtualKey(uint code, uint type);
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n);
    // First visible top-level window of the process whose title equals (or contains) the text.
    public static IntPtr FindTitled(uint target, string text, bool exact) {
        IntPtr found = IntPtr.Zero;
        EnumWindows((h, l) => {
            uint pid; GetWindowThreadProcessId(h, out pid);
            if (pid != target || !IsWindowVisible(h)) return true;
            var sb = new System.Text.StringBuilder(512); GetWindowText(h, sb, 512);
            var t = sb.ToString();
            if (exact ? t == text : t.Contains(text)) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
}
"@
New-Item -ItemType Directory -Force $OutDir | Out-Null
if ($AttachPid -ne 0) {
    $p = Get-Process -Id $AttachPid -ErrorAction Stop
    $Keep = $true
} else {
    $psi = @{ FilePath = $Exe; PassThru = $true; WorkingDirectory = (Split-Path $Exe) }
    if ($ArgList -ne "") { $psi.ArgumentList = $ArgList }
    $p = Start-Process @psi -RedirectStandardError (Join-Path $OutDir "drive.log")
}

# The window steps act on: the main window ("Agentic Driver"), or the one 'target:' named.
$script:Target = ""
function Get-Frame {
    $p.Refresh()
    $h = [IntPtr]::Zero
    if ($script:Target -ne "") { $h = [DriveNative]::FindTitled([uint32]$p.Id, $script:Target, $false) }
    else { $h = [DriveNative]::FindTitled([uint32]$p.Id, "Agentic Driver", $true) }
    if ($h -eq [IntPtr]::Zero) { $h = $p.MainWindowHandle }
    $r = New-Object DriveNative+RECT
    [void][DriveNative]::DwmGetWindowAttribute($h, 9, [ref]$r, 16)
    return @{ Handle = $h; Rect = $r }
}
function Focus-Window {
    $f = Get-Frame
    # An Alt tap lifts the foreground lock so SetForegroundWindow succeeds from this process.
    [DriveNative]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [DriveNative]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [void][DriveNative]::SetForegroundWindow($f.Handle)
    Start-Sleep -Milliseconds 150
}
function To-Screen([int]$x, [int]$y) {
    $f = Get-Frame
    return @(($f.Rect.Left + $x), ($f.Rect.Top + $y))
}
function Mouse([uint32]$flag, [int]$data = 0) { [DriveNative]::mouse_event($flag, 0, 0, $data, [UIntPtr]::Zero) }

# ---- posted input ----
function Post([uint32]$msg, [long]$w, [long]$l) {
    $h = (Get-Frame).Handle
    [void][DriveNative]::PostMessage($h, $msg, [IntPtr]$w, [IntPtr]$l)
}
# Frame-relative (screenshot) coordinates to a client-coordinate lParam.
function ClientLParam([int]$x, [int]$y) {
    $f = Get-Frame
    $pt = New-Object DriveNative+POINT
    $pt.X = $f.Rect.Left + $x; $pt.Y = $f.Rect.Top + $y
    [void][DriveNative]::ScreenToClient($f.Handle, [ref]$pt)
    return ([long]($pt.Y -band 0xFFFF) -shl 16) -bor ([long]($pt.X -band 0xFFFF))
}
function PClick([int]$x, [int]$y, [uint32]$down, [uint32]$up, [int]$mk) {
    $l = ClientLParam $x $y
    Post 0x0200 0 $l; Start-Sleep -Milliseconds 60
    Post $down $mk $l; Start-Sleep -Milliseconds 40
    Post $up 0 $l; Start-Sleep -Milliseconds 150
}
$VKeys = @{ enter = 0x0D; esc = 0x1B; tab = 0x09; back = 0x08; del = 0x2E; up = 0x26; down = 0x28; left = 0x25; right = 0x27;
    home = 0x24; end = 0x23; pgup = 0x21; pgdn = 0x22; space = 0x20 }
for ($i = 1; $i -le 12; $i++) { $VKeys["f$i"] = 0x6F + $i }
# Modifiers for a posted key: the shell reads them with GetKeyState, so share its input state
# (AttachThreadInput) and set them there for the duration of the key press.
function PKey([string]$spec) {
    $a = $spec.Split(","); $name = $a[0].Trim().ToLower()
    if ($VKeys.ContainsKey($name)) { $vk = $VKeys[$name] }
    elseif ($name.StartsWith("0x")) { $vk = [Convert]::ToInt32($name.Substring(2), 16) }
    elseif ($name.Length -eq 1) { $vk = [int][char]$name.ToUpper() }
    else { throw "unknown key '$name'" }
    $mods = @()
    if ($a.Length -gt 1) { foreach ($m in $a[1].Split("+")) { switch ($m.Trim()) { "ctrl" { $mods += 0x11 } "shift" { $mods += 0x10 } "alt" { $mods += 0x12 } } } }
    $h = (Get-Frame).Handle
    $target = [DriveNative]::GetWindowThreadProcessId($h, [IntPtr]::Zero)
    $me = [DriveNative]::GetCurrentThreadId()
    $attached = $false
    if ($mods.Count -gt 0) {
        $attached = [DriveNative]::AttachThreadInput($me, $target, $true)
        $ks = New-Object byte[] 256; [void][DriveNative]::GetKeyboardState($ks)
        foreach ($m in $mods) { $ks[$m] = 0x80; if ($m -eq 0x11) { $ks[0xA2] = 0x80 } elseif ($m -eq 0x10) { $ks[0xA0] = 0x80 } else { $ks[0xA4] = 0x80 } }
        [void][DriveNative]::SetKeyboardState($ks)
    }
    $scan = [long][DriveNative]::MapVirtualKey([uint32]$vk, 0)
    Post 0x0100 $vk (1 -bor ($scan -shl 16)); Start-Sleep -Milliseconds 40
    Post 0x0101 $vk (1 -bor ($scan -shl 16) -bor 0xC0000000); Start-Sleep -Milliseconds 150
    if ($mods.Count -gt 0) {
        $ks = New-Object byte[] 256; [void][DriveNative]::GetKeyboardState($ks)
        foreach ($m in @(0x11, 0x10, 0x12, 0xA0, 0xA2, 0xA4)) { $ks[$m] = 0 }
        [void][DriveNative]::SetKeyboardState($ks)
        if ($attached) { [void][DriveNative]::AttachThreadInput($me, $target, $false) }
    }
}

# Wait for the window.
for ($i = 0; $i -lt 100; $i++) { $p.Refresh(); if ($p.MainWindowHandle -ne 0) { break }; Start-Sleep -Milliseconds 100 }
$sep = if ($Steps.Contains(";;")) { ";;" } else { ";" }
foreach ($step in ($Steps -split [regex]::Escape($sep))) {
    if ($step.Trim() -eq "") { continue }
    $kind, $arg = $step.Split(":", 2)
    switch ($kind.Trim()) {
        "wait" { Start-Sleep -Milliseconds ([int]$arg) }
        "keys" { Focus-Window; [System.Windows.Forms.SendKeys]::SendWait($arg); Start-Sleep -Milliseconds 120 }
        "type" {
            Focus-Window
            $esc = [regex]::Replace($arg, '[+^%~(){}\[\]]', { param($m) "{" + $m.Value + "}" })
            [System.Windows.Forms.SendKeys]::SendWait($esc); Start-Sleep -Milliseconds 120
        }
        # Same as keys/type, but sent to whatever window has the focus (a native dialog the
        # app opened, e.g. the folder picker) instead of first focusing the main window.
        "fgkeys" { [System.Windows.Forms.SendKeys]::SendWait($arg); Start-Sleep -Milliseconds 120 }
        "fgtype" {
            $esc = [regex]::Replace($arg, '[+^%~(){}\[\]]', { param($m) "{" + $m.Value + "}" })
            [System.Windows.Forms.SendKeys]::SendWait($esc); Start-Sleep -Milliseconds 120
        }
        "vk" {
            # vk:<mods>,<hex vk>  e.g. vk:ctrl,C0 (the key in the US ` position; Ö on German layouts)
            Focus-Window
            $a = $arg.Split(","); $mods = @()
            foreach ($m in $a[0].Split("+")) { switch ($m) { "ctrl" { $mods += 0x11 } "shift" { $mods += 0x10 } "alt" { $mods += 0x12 } } }
            $vk = [Convert]::ToByte($a[1], 16)
            foreach ($m in $mods) { [DriveNative]::keybd_event($m, 0, 0, [UIntPtr]::Zero) }
            [DriveNative]::keybd_event($vk, 0, 0, [UIntPtr]::Zero); [DriveNative]::keybd_event($vk, 0, 2, [UIntPtr]::Zero)
            [array]::Reverse($mods); foreach ($m in $mods) { [DriveNative]::keybd_event($m, 0, 2, [UIntPtr]::Zero) }
            Start-Sleep -Milliseconds 150
        }
        "move" { $a = $arg.Split(",");$s = To-Screen $a[0] $a[1]; [void][DriveNative]::SetCursorPos($s[0], $s[1]); Start-Sleep -Milliseconds 150 }
        "click" { $a = $arg.Split(","); $s = To-Screen $a[0] $a[1]; [void][DriveNative]::SetCursorPos($s[0], $s[1]); Start-Sleep -Milliseconds 60; Mouse 2; Mouse 4; Start-Sleep -Milliseconds 150 }
        "rclick" { $a = $arg.Split(","); $s = To-Screen $a[0] $a[1]; [void][DriveNative]::SetCursorPos($s[0], $s[1]); Start-Sleep -Milliseconds 60; Mouse 8; Mouse 16; Start-Sleep -Milliseconds 150 }
        "dclick" { $a = $arg.Split(","); $s = To-Screen $a[0] $a[1]; [void][DriveNative]::SetCursorPos($s[0], $s[1]); Start-Sleep -Milliseconds 60; Mouse 2; Mouse 4; Start-Sleep -Milliseconds 40; Mouse 2; Mouse 4; Start-Sleep -Milliseconds 150 }
        "wheel" { $a = $arg.Split(","); $s = To-Screen $a[0] $a[1]; [void][DriveNative]::SetCursorPos($s[0], $s[1]); Start-Sleep -Milliseconds 60; Mouse 0x0800 ([int]$a[2]); Start-Sleep -Milliseconds 100 }
        "drag" {
            $a = $arg.Split(","); $s1 = To-Screen $a[0] $a[1]; $s2 = To-Screen $a[2] $a[3]
            [void][DriveNative]::SetCursorPos($s1[0], $s1[1]); Start-Sleep -Milliseconds 80; Mouse 2
            for ($k = 1; $k -le 12; $k++) {
                $x = [int]($s1[0] + ($s2[0] - $s1[0]) * $k / 12); $y = [int]($s1[1] + ($s2[1] - $s1[1]) * $k / 12)
                [void][DriveNative]::SetCursorPos($x, $y); Start-Sleep -Milliseconds 30
            }
            Start-Sleep -Milliseconds 100; Mouse 4; Start-Sleep -Milliseconds 150
        }
        "resize" {
            $a = $arg.Split(","); $f = Get-Frame; $wr = New-Object DriveNative+RECT
            [void][DriveNative]::GetWindowRect($f.Handle, [ref]$wr)
            [void][DriveNative]::MoveWindow($f.Handle, $wr.Left, $wr.Top, [int]$a[0], [int]$a[1], $true); Start-Sleep -Milliseconds 300
        }
        "shot" { & "$PSScriptRoot\shot.ps1" -ProcessId $p.Id -Out (Join-Path $OutDir "$arg.png") -Hwnd ([int64](Get-Frame).Handle) }
        # target:<title text>  later steps act on the process's window whose title contains it
        # (a pop-out panel window); 'target:' alone goes back to the main window.
        "target" { $script:Target = "$arg".Trim() }
        # The screen under the main window, including native dialogs drawn over it.
        "screen" { & "$PSScriptRoot\shot.ps1" -ProcessId $p.Id -Out (Join-Path $OutDir "$arg.png") -Mode screen }
        "mem" {
            # Append working set, private bytes, CPU time and GPU memory to <OutDir>\mem.txt.
            $p.Refresh()
            $gpu = ""
            try {
                $c = Get-Counter -Counter "\GPU Process Memory(pid_$($p.Id)_*)\Dedicated Usage", "\GPU Process Memory(pid_$($p.Id)_*)\Shared Usage" -ErrorAction Stop
                $ded = ($c.CounterSamples | Where-Object { $_.Path -like "*dedicated usage" } | Measure-Object CookedValue -Sum).Sum
                $sh = ($c.CounterSamples | Where-Object { $_.Path -like "*shared usage" } | Measure-Object CookedValue -Sum).Sum
                $gpu = " gpu_dedicated_mb={0:N1} gpu_shared_mb={1:N1}" -f ($ded / 1MB), ($sh / 1MB)
            } catch { $gpu = " gpu=unavailable" }
            $line = "{0} t_s={8:N2} ws_mb={1:N1} private_mb={2:N1} peak_ws_mb={3:N1} cpu_s={4:N2} threads={5} handles={6}{7}" -f $arg, ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB), ($p.PeakWorkingSet64 / 1MB), $p.TotalProcessorTime.TotalSeconds, $p.Threads.Count, $p.HandleCount, $gpu, ((Get-Date) - $p.StartTime).TotalSeconds
            Add-Content -Path (Join-Path $OutDir "mem.txt") -Value $line
            Write-Output $line
        }
        "pclick" { $a = $arg.Split(","); PClick $a[0] $a[1] 0x0201 0x0202 1 }
        "prclick" { $a = $arg.Split(","); PClick $a[0] $a[1] 0x0204 0x0205 2 }
        "pdclick" {
            $a = $arg.Split(","); $l = ClientLParam $a[0] $a[1]
            Post 0x0200 0 $l; Start-Sleep -Milliseconds 60
            Post 0x0201 1 $l; Post 0x0202 0 $l; Start-Sleep -Milliseconds 30
            Post 0x0201 1 $l; Post 0x0202 0 $l; Start-Sleep -Milliseconds 150
        }
        "pmove" { $a = $arg.Split(","); Post 0x0200 0 (ClientLParam $a[0] $a[1]); Start-Sleep -Milliseconds 150 }
        "pwheel" {
            $a = $arg.Split(","); $sc = To-Screen $a[0] $a[1]
            Post 0x0200 0 (ClientLParam $a[0] $a[1]); Start-Sleep -Milliseconds 30
            $w = ([long]([int]$a[2] -band 0xFFFF) -shl 16)
            Post 0x020A $w (([long]($sc[1] -band 0xFFFF) -shl 16) -bor ([long]($sc[0] -band 0xFFFF))); Start-Sleep -Milliseconds 120
        }
        "pdrag" {
            $a = $arg.Split(",")
            $l1 = ClientLParam $a[0] $a[1]
            Post 0x0200 0 $l1; Start-Sleep -Milliseconds 60; Post 0x0201 1 $l1; Start-Sleep -Milliseconds 60
            for ($k = 1; $k -le 12; $k++) {
                $x = [int]([int]$a[0] + ([int]$a[2] - [int]$a[0]) * $k / 12); $y = [int]([int]$a[1] + ([int]$a[3] - [int]$a[1]) * $k / 12)
                Post 0x0200 1 (ClientLParam $x $y); Start-Sleep -Milliseconds 30
            }
            Post 0x0202 0 (ClientLParam $a[2] $a[3]); Start-Sleep -Milliseconds 150
        }
        "ptype" {
            foreach ($ch in $arg.ToCharArray()) { Post 0x0102 ([int]$ch) 1; Start-Sleep -Milliseconds 8 }
            Start-Sleep -Milliseconds 120
        }
        "pkey" { PKey $arg }
        "close" {
            # WM_CLOSE to the target window; closing the main window ends the process.
            Post 0x0010 0 0
            if ($script:Target -eq "") { [void]$p.WaitForExit(5000); $Keep = $true } else { Start-Sleep -Milliseconds 300 }
        }
        default { Write-Error "unknown step '$step'" }
    }
}
if (-not $Keep) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } else { Write-Output "pid=$($p.Id)" }
