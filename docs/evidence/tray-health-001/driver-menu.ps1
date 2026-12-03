$ErrorActionPreference = 'Continue'
$log = 'C:\Users\cui\.fleetd\shots\tray-health-menu.log'
New-Item -ItemType Directory -Force -Path 'C:\Users\cui\.fleetd\shots' | Out-Null
"=== driver start $(Get-Date -Format o)" | Out-File $log -Encoding utf8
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
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
}
"@ -ErrorAction SilentlyContinue

# pure C# scan: the hidden tray host window of the tray process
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
}
"@
Add-Type -TypeDefinition $scan -ErrorAction SilentlyContinue
$target = [Finder]::Find('FleetdTrayHost')
"tray hwnd: $target" | Out-File $log -Append -Encoding utf8
if ($target -eq [IntPtr]::Zero) { "FAIL no FleetdTrayHost" | Out-File $log -Append -Encoding utf8; exit 1 }

# open the context menu: WM_APP+1 (0x8001), lparam low word WM_RBUTTONUP (0x205)
[void][WScan]::PostMessage($target, 0x8001, [IntPtr]::Zero, [IntPtr]0x205)
Start-Sleep -Milliseconds 900

$menu = [Finder]::Find('#32768')
"menu hwnd: $menu" | Out-File $log -Append -Encoding utf8
if ($menu -eq [IntPtr]::Zero) { "FAIL no #32768" | Out-File $log -Append -Encoding utf8; exit 1 }
$r = New-Object WScan+RECT
[void][WScan]::GetWindowRect($menu, [ref]$r)
"menu rect: $($r.L),$($r.T),$($r.R),$($r.B)" | Out-File $log -Append -Encoding utf8

# screenshots in the same driver: menu crop + full desktop
$cw = $r.R - $r.L + 8; $ch = $r.B - $r.T + 8
$bmp = New-Object System.Drawing.Bitmap $cw, $ch
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.L, $r.T, 0, 0, (New-Object System.Drawing.Size $cw, $ch))
$bmp.Save('C:\Users\cui\.fleetd\shots\tray-health-menu.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
$fb = New-Object System.Drawing.Bitmap ([System.Windows.Forms.Screen]::PrimaryScreen.Bounds.Width), ([System.Windows.Forms.Screen]::PrimaryScreen.Bounds.Height)
$g2 = [System.Drawing.Graphics]::FromImage($fb)
$g2.CopyFromScreen(0, 0, 0, 0, $fb.Size)
$fb.Save('C:\Users\cui\.fleetd\shots\tray-health-full.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g2.Dispose(); $fb.Dispose()
"saved shots" | Out-File $log -Append -Encoding utf8

# UIA menu dump
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$root = [System.Windows.Automation.AutomationElement]::FromHandle($menu)
$cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::MenuItem)
$items = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)
"menu items: $($items.Count)" | Out-File $log -Append -Encoding utf8
foreach ($i in $items) {
    $n = $i.Current.Name
    if ($n) { "ITEM: $n" | Out-File $log -Append -Encoding utf8 }
}

# close the menu (Esc), then write the crop back as base64 for the caller
[void][WScan]::PostMessage($menu, 0x0100, [IntPtr]0x1B, [IntPtr]::Zero)
[void][WScan]::PostMessage($menu, 0x0101, [IntPtr]0x1B, [IntPtr]::Zero)
"=== done $(Get-Date -Format o)" | Out-File $log -Append -Encoding utf8
$b64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes('C:\Users\cui\.fleetd\shots\tray-health-menu.png'))
[IO.File]::WriteAllText('C:\Users\cui\.fleetd\shots\tray-health-menu.b64', $b64)
"b64 written: $($b64.Length)" | Out-File $log -Append -Encoding utf8
