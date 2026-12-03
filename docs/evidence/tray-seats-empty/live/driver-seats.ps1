$ErrorActionPreference = 'Continue'
$log = 'C:\Users\cui\.fleetd\shots\seats-open.log'
New-Item -ItemType Directory -Force -Path 'C:\Users\cui\.fleetd\shots' | Out-Null
"=== driver seats-open v1 start $(Get-Date -Format o)" | Out-File $log -Encoding utf8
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
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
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

$hostsArr = New-Object 'IntPtr[]' 8
$n = [Finder]::FindAll('FleetdTrayHost', $hostsArr, 8)
"host windows: $n" | Out-File $log -Append -Encoding utf8
$target = $hostsArr[0]
if ($n -eq 0) { "FAIL no FleetdTrayHost" | Out-File $log -Append -Encoding utf8; exit 1 }
$ownerPid = [uint32]0
[void][WScan]::GetWindowThreadProcessId($target, [ref]$ownerPid)
"hwnd $target owner pid: $ownerPid" | Out-File $log -Append -Encoding utf8

function Wait-Menu([int]$ms) {
    for ($i = 0; $i -lt $ms; $i += 150) {
        Start-Sleep -Milliseconds 150
        $arr = New-Object 'IntPtr[]' 8
        $cnt = [Finder]::FindAll('#32768', $arr, 8)
        for ($k = 0; $k -lt $cnt; $k++) {
            if ([WScan]::IsWindowVisible($arr[$k])) { return $arr[$k] }
        }
    }
    return [IntPtr]::Zero
}

Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$menu = [IntPtr]::Zero
$icon = $null
foreach ($cls in @('Shell_TrayWnd', 'NotifyIconOverflowWindow')) {
    $hw = [Finder]::Find($cls)
    if ($hw -eq [IntPtr]::Zero) { continue }
    $rootEl = [System.Windows.Automation.AutomationElement]::FromHandle($hw)
    $cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::Button)
    $btns = $rootEl.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
    foreach ($b in $btns) {
        $nm = $b.Current.Name
        if (-not $icon -and $nm -and $nm.ToLower().StartsWith('fleetd')) { $icon = $b }
    }
    if ($icon) { break }
}
if ($icon) {
    $r = $icon.Current.BoundingRectangle
    $cx = [int]($r.X + $r.Width / 2); $cy = [int]($r.Y + $r.Height / 2)
    "icon center $cx,$cy" | Out-File $log -Append -Encoding utf8
    [void][WScan]::SetCursorPos($cx, $cy)
    Start-Sleep -Milliseconds 200
    [WScan]::mouse_event(0x0008, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 80
    [WScan]::mouse_event(0x0010, 0, 0, 0, [UIntPtr]::Zero)
    $menu = Wait-Menu 6000
    "menu: $menu" | Out-File $log -Append -Encoding utf8
}
if ($menu -eq [IntPtr]::Zero) { "FAIL no menu" | Out-File $log -Append -Encoding utf8; exit 1 }
$rect = New-Object WScan+RECT
[void][WScan]::GetWindowRect($menu, [ref]$rect)
"menu rect: $($rect.L),$($rect.T),$($rect.R),$($rect.B)" | Out-File $log -Append -Encoding utf8

# hover the LAST row (the seats container) -> its submenu pops to the right
$hx = $rect.L + 220; $hy = $rect.B - 18
[void][WScan]::SetCursorPos($hx, $hy)
"hover $hx,$hy" | Out-File $log -Append -Encoding utf8
Start-Sleep -Milliseconds 900
# the submenu is a second #32768 window to the right of the main menu
$menus = New-Object 'IntPtr[]' 8
$mn = [Finder]::FindAll('#32768', $menus, 8)
$sub = [IntPtr]::Zero
for ($i = 0; $i -lt $mn; $i++) {
    if ($menus[$i] -eq $menu) { continue }
    $sr = New-Object WScan+RECT
    [void][WScan]::GetWindowRect($menus[$i], [ref]$sr)
    "cand $($menus[$i]): $($sr.L),$($sr.T),$($sr.R),$($sr.B)" | Out-File $log -Append -Encoding utf8
    if ($sr.L -ge $rect.L + 150 -and [WScan]::IsWindowVisible($menus[$i])) { $sub = $menus[$i]; $srect = $sr }
}
"submenu: $sub" | Out-File $log -Append -Encoding utf8
if ($sub -eq [IntPtr]::Zero) { "FAIL no submenu" | Out-File $log -Append -Encoding utf8; exit 1 }
"submenu rect: $($srect.L),$($srect.T),$($srect.R),$($srect.B)" | Out-File $log -Append -Encoding utf8

# combined crop: menu + submenu
$cx0 = [Math]::Min($rect.L, $srect.L); $cy0 = [Math]::Min($rect.T, $srect.T)
$cx1 = [Math]::Max($rect.R, $srect.R); $cy1 = [Math]::Max($rect.B, $srect.B)
$cw = $cx1 - $cx0 + 8; $ch = $cy1 - $cy0 + 8
$bmp = New-Object System.Drawing.Bitmap $cw, $ch
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($cx0, $cy0, 0, 0, (New-Object System.Drawing.Size $cw, $ch))
$bmp.Save('C:\Users\cui\.fleetd\shots\seats-submenu.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
"saved combined $($cw)x${ch}" | Out-File $log -Append -Encoding utf8

# close menu
[void][WScan]::PostMessage($menu, 0x0100, [IntPtr]0x1B, [IntPtr]::Zero)
if ($sub -ne [IntPtr]::Zero) { [void][WScan]::PostMessage($sub, 0x0100, [IntPtr]0x1B, [IntPtr]::Zero) }
"=== done $(Get-Date -Format o)" | Out-File $log -Append -Encoding utf8
$b64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes('C:\Users\cui\.fleetd\shots\seats-submenu.png'))
[IO.File]::WriteAllText('C:\Users\cui\.fleetd\shots\seats-submenu.b64', $b64)
"b64 written: $($b64.Length)" | Out-File $log -Append -Encoding utf8
