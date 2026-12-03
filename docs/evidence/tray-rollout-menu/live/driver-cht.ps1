$ErrorActionPreference = 'Continue'
$log = 'C:\Users\admin\.fleetd\shots\tray-rollout-cht.log'
New-Item -ItemType Directory -Force -Path 'C:\Users\admin\.fleetd\shots' | Out-Null
"=== driver v12 start $(Get-Date -Format o)" | Out-File $log -Encoding utf8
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
    [DllImport("oleacc.dll")] public static extern int AccessibleObjectFromWindow(IntPtr hwnd, uint id, ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object ppv);
    [DllImport("oleacc.dll")] public static extern int AccessibleChildren(object paccContainer, int iChildStart, int cChildren, [Out] object[] rgvarChildren, out int pcObtained);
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
$live = Get-Process tray,fleetd-tray -ErrorAction SilentlyContinue | ForEach-Object { $_.Id }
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

# path A skipped: headless (disconnected console) session - real input never
# reaches the shell here, and the screenshots come back black. The synthetic
# callback post is the reliable open path in this session state (nothing
# competes for foreground, so the menu stays up).
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$menu = [IntPtr]::Zero
for ($try = 1; $try -le 3 -and $menu -eq [IntPtr]::Zero; $try++) {
    [void][WScan]::SetForegroundWindow($target)
    Start-Sleep -Milliseconds 300
    [void][WScan]::PostMessage($target, 0x8001, [IntPtr]::Zero, [IntPtr]0x205)
    $menu = Wait-Menu 6000
    if ($menu -eq [IntPtr]::Zero) { "open post ${try}: no #32768" | Out-File $log -Append -Encoding utf8 }
    else { "menu up on post $try" | Out-File $log -Append -Encoding utf8 }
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
$bmp.Save('C:\Users\admin\.fleetd\shots\tray-rollout-cht.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g.Dispose(); $bmp.Dispose()
$fb = New-Object System.Drawing.Bitmap ([System.Windows.Forms.Screen]::PrimaryScreen.Bounds.Width), ([System.Windows.Forms.Screen]::PrimaryScreen.Bounds.Height)
$g2 = [System.Drawing.Graphics]::FromImage($fb)
$g2.CopyFromScreen(0, 0, 0, 0, $fb.Size)
$fb.Save('C:\Users\admin\.fleetd\shots\tray-rollout-cht-full.png', [System.Drawing.Imaging.ImageFormat]::Png)
$g2.Dispose(); $fb.Dispose()
"saved shots" | Out-File $log -Append -Encoding utf8

# MSAA menu dump, all inside C# (PS-side marshaling of the IAccessible calls
# throws silently - variable stays unset, prints empty). UIA's tree walk
# returns 0 nodes on an open TrackPopupMenu menu; MSAA sees it.
$msaa = @"
using System;
using System.Runtime.InteropServices;
public static class Msaa {
    [DllImport("oleacc.dll")] public static extern int AccessibleObjectFromWindow(IntPtr hwnd, uint id, ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object ppv);
    [DllImport("oleacc.dll")] public static extern int AccessibleChildren(object paccContainer, int iChildStart, int cChildren, [Out] object[] rgvarChildren, out int pcObtained);
    public static string Rows(IntPtr hwnd) {
        try {
            Guid iid = new Guid("618736e0-3c3d-11cf-810c-00aa00389b71");
            object obj;
            int hr = AccessibleObjectFromWindow(hwnd, 0xFFFFFFFC, ref iid, out obj);
            if (hr != 0 || obj == null) { return "hr=" + hr; }
            var acc = (Accessibility.IAccessible)obj;
            string s = "name=[" + acc.accName + "] children=" + acc.accChildCount;
            object[] kids = new object[acc.accChildCount];
            int got;
            int hr2 = AccessibleChildren(acc, 0, acc.accChildCount, kids, out got);
            s += " chr=" + hr2 + " got=" + got;
            for (int i = 0; i < got; i++) {
                string nm;
                var ca = kids[i] as Accessibility.IAccessible;
                if (ca != null) { nm = ca.accName; } else { nm = "(childid " + kids[i] + ")"; }
                s += " |ROW " + i + ": " + nm;
            }
            return s;
        } catch (Exception e) { return "EXC " + e.Message; }
    }
}
"@
try { Add-Type -TypeDefinition $msaa -ReferencedAssemblies Accessibility -ErrorAction Stop; "msaa type ok" | Out-File $log -Append -Encoding utf8 } catch { "msaa type FAIL: $($_.Exception.Message)" | Out-File $log -Append -Encoding utf8 }
$raw = ''
try { $raw = [Msaa]::Rows($menu) } catch { $raw = "call EXC $($_.Exception.Message)" }
"MSAA RAW: $raw" | Out-File $log -Append -Encoding utf8
$raw -split ' \|ROW ' | ForEach-Object { "ROW: $_" | Out-File $log -Append -Encoding utf8 }

# close the menu (Esc), then hand the crop back as base64
[void][WScan]::PostMessage($menu, 0x0100, [IntPtr]0x1B, [IntPtr]::Zero)
[void][WScan]::PostMessage($menu, 0x0101, [IntPtr]0x1B, [IntPtr]::Zero)
"=== done $(Get-Date -Format o)" | Out-File $log -Append -Encoding utf8
$b64 = [Convert]::ToBase64String([IO.File]::ReadAllBytes('C:\Users\admin\.fleetd\shots\tray-rollout-cht.png'))
[IO.File]::WriteAllText('C:\Users\admin\.fleetd\shots\tray-rollout-cht.b64', $b64)
"b64 written: $($b64.Length)" | Out-File $log -Append -Encoding utf8
