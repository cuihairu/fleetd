$ErrorActionPreference = 'Continue'
$log = 'C:\Users\cui\.fleetd\shots\tray-rollout-imac.log'
New-Item -ItemType Directory -Force -Path 'C:\Users\cui\.fleetd\shots' | Out-Null
"=== driver v7 start $(Get-Date -Format o)" | Out-File $log -Encoding utf8
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public class WScan {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lp);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lp);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder sb, int max);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wp, IntPtr lp);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
}
"@ -ErrorAction SilentlyContinue
[void][WScan]::SetProcessDPIAware()

$scan = @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class Finder {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lp);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lp);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder sb, int max);
    public static IntPtr Find(string cls) {
        IntPtr found = IntPtr.Zero;
        EnumWindows(delegate(IntPtr h, IntPtr l) {
            StringBuilder sb = new StringBuilder(256);
            GetClassName(h, sb, 256);
            if (sb.ToString() == cls) { found = h; return false; }
            return true;
        }, IntPtr.Zero);
        return found;
    }
    public static int FindAll(string cls, IntPtr[] outBuf, int max) {
        int n = 0;
        EnumWindows(delegate(IntPtr h, IntPtr l) {
            StringBuilder sb = new StringBuilder(256);
            GetClassName(h, sb, 256);
            if (sb.ToString() == cls && n < max) { outBuf[n++] = h; }
            return true;
        }, IntPtr.Zero);
        return n;
    }
}
"@
Add-Type -TypeDefinition $scan -ErrorAction SilentlyContinue

$hosts = New-Object 'IntPtr[]' 8
$n = [Finder]::FindAll('FleetdTrayHost', $hosts, 8)
"host windows: $n" | Out-File $log -Append -Encoding utf8
$target = $hosts[0]
if ($n -eq 0) { "FAIL no FleetdTrayHost" | Out-File $log -Append -Encoding utf8; exit 1 }
$live = Get-Process tray -ErrorAction SilentlyContinue | ForEach-Object { $_.Id }
"live tray pids: $($live -join ',')" | Out-File $log -Append -Encoding utf8
$ownerPid = [uint32]0
$threadId = [WScan]::GetWindowThreadProcessId($target, [ref]$ownerPid)
"hwnd $target owner pid: $ownerPid (thread $threadId)" | Out-File $log -Append -Encoding utf8

function Wait-Menu([int]$ms) {
    for ($i = 0; $i -lt $ms; $i += 150) {
        Start-Sleep -Milliseconds 150
        $h = [Finder]::Find('#32768')
        if ($h -ne [IntPtr]::Zero) { return $h }
    }
    return [IntPtr]::Zero
}

# path A: real input - UIA-find the fleetd tray icon, physically right-click it.
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$menu = [IntPtr]::Zero
$icon = $null
foreach ($cls in @('Shell_TrayWnd', 'NotifyIconOverflowWindow')) {
    $hw = [Finder]::Find($cls)
    if ($hw -eq [IntPtr]::Zero) { "no $cls window" | Out-File $log -Append -Encoding utf8; continue }
    $rootEl = [System.Windows.Automation.AutomationElement]::FromHandle($hw)
    $cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button)
    $btns = $rootEl.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
    foreach ($b in $btns) {
        $nm = $b.Current.Name
        "button [$cls]: $nm" | Out-File $log -Append -Encoding utf8
        if (-not $icon -and $nm -and $nm.ToLower().StartsWith('fleetd')) { $icon = $b }
    }
    if ($icon) { break }
}
if ($icon) {
    $r = $icon.Current.BoundingRectangle
    $cx = [int]($r.X + $r.Width / 2); $cy = [int]($r.Y + $r.Height / 2)
    "icon rect: $($r.X),$($r.Y) $($r.Width)x$($r.Height) center $cx,$cy" | Out-File $log -Append -Encoding utf8
    [void][WScan]::SetCursorPos($cx, $cy)
    Start-Sleep -Milliseconds 200
    [WScan]::mouse_event(0x0008, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 80
    [WScan]::mouse_event(0x0010, 0, 0, 0, [UIntPtr]::Zero)
    $menu = Wait-Menu 6000
    if ($menu -eq [IntPtr]::Zero) { "path A (real right-click at $cx,$cy): no #32768" | Out-File $log -Append -Encoding utf8 }
    else { "path A: menu up" | Out-File $log -Append -Encoding utf8 }
} else {
    "path A skipped: no fleetd tray icon found" | Out-File $log -Append -Encoding utf8
}

# path B fallback: foreground the host, then post the callback message.
if ($menu -eq [IntPtr]::Zero) {
    [void][WScan]::SetForegroundWindow($target)
    Start-Sleep -Milliseconds 300
    [void][WScan]::PostMessage($target, 0x8001, [IntPtr]::Zero, [IntPtr]0x205)
    $menu = Wait-Menu 6000
    if ($menu -eq [IntPtr]::Zero) { "path B (foreground+post): no #32768" | Out-File $log -Append -Encoding utf8 }
    else { "path B: menu up" | Out-File $log -Append -Encoding utf8 }
}

"menu hwnd: $menu" | Out-File $log -Append -Encoding utf8
if ($menu -eq [IntPtr]::Zero) { "FAIL no #32768" | Out-File $log -Append -Encoding utf8; exit 1 }
$rect = New-Object WScan+RECT
[void][WScan]::GetWindowRect($menu, [ref]$rect)
"menu rect: $($rect.L),$($rect.T),$($rect.R),$($rect.B)" | Out-File $log -Append -Encoding utf8

# screenshots: menu crop + full desktop
$cw = $rect.R - $rect.L + 8; $ch = $rect.B - $rect.T + 8
$bmp = New-Object System.Drawing.Bitmap $cw, $ch
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($rect.L, $rect.T, 0, 0, (New-Object System.Drawing.Size $cw, $ch))
$bmp.Save('C:\Users\cui\.fleetd\shots\tray-rollout-imac.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
$fb = New-Object System.Drawing.Bitmap ([System.Windows.Forms.Screen]::PrimaryScreen.Bounds.Width), ([System.Windows.Forms.Screen]::PrimaryScreen.Bounds.Height)
$g2 = [System.Drawing.Graphics]::FromImage($fb)
$g2.CopyFromScreen(0, 0, 0, 0, $fb.Size)
$fb.Save('C:\Users\cui\.fleetd\shots\tray-rollout-imac-full.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g2.Dispose(); $fb.Dispose()
"saved shots" | Out-File $log -Append -Encoding utf8

# UIA menu dump
$menuEl = [System.Windows.Automation.AutomationElement]::FromHandle($menu)
$items = $menuEl.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
"menu nodes: $($items.Count)" | Out-File $log -Append -Encoding utf8
foreach ($i in $items) {
    $n2 = $i.Current.Name
    if ($n2) { "NODE: [$($i.Current.ControlType.ProgrammaticName)] $n2" | Out-File $log -Append -Encoding utf8 }
}

# close the menu (Esc), then hand the crop back as base64
[void][WScan]::PostMessage($menu, 0x0100, [IntPtr]0x1B, [IntPtr]::Zero)
[void][WScan]::PostMessage($menu, 0x0101, [IntPtr]0x1B, [IntPtr]::Zero)
"=== done $(Get-Date -Format o)" | Out-File $log -Append -Encoding utf8
$b64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes('C:\Users\cui\.fleetd\shots\tray-rollout-imac.png'))
[IO.File]::WriteAllText('C:\Users\cui\.fleetd\shots\tray-rollout-imac.b64', $b64)
"b64 written: $($b64.Length)" | Out-File $log -Append -Encoding utf8
