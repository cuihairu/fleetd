$ErrorActionPreference = 'Continue'
$out = 'C:\Users\cui\.fleetd\shots\tray-health-full.b64'
Add-Type -AssemblyName System.Drawing
Add-Type -AssemblyName System.Windows.Forms
Add-Type -TypeDefinition @"
using System.Runtime.InteropServices;
public static class Dpi { [DllImport("user32.dll")] public static extern bool SetProcessDPIAware(); }
"@
[void][Dpi]::SetProcessDPIAware()
$fb = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap $fb.Width, $fb.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($fb.X, $fb.Y, 0, 0, $bmp.Size)
$g.Dispose()
# downscale to 1280 wide so the base64 fits one transfer
$w = 1280; $h = [int]($bmp.Height * $w / $bmp.Width)
$small = New-Object System.Drawing.Bitmap $w, $h
$g2 = [System.Drawing.Graphics]::FromImage($small)
$g2.InterpolationMode = 'HighQualityBicubic'
$g2.DrawImage($bmp, 0, 0, $w, $h)
$g2.Dispose(); $bmp.Dispose()
$enc = [System.Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() | Where-Object { $_.MimeType -eq 'image/jpeg' }
$ep = New-Object System.Drawing.Imaging.EncoderParameters 1
$ep.Param[0] = New-Object System.Drawing.Imaging.EncoderParameter([System.Drawing.Imaging.Encoder]::Quality, 60L)
$ms = New-Object System.IO.MemoryStream
$small.Save($ms, $enc, $ep); $small.Dispose()
[IO.File]::WriteAllText($out, [Convert]::ToBase64String($ms.ToArray()))
"jpg bytes: $($ms.Length) b64: $((Get-Item $out).Length)"
