$b = [IO.File]::ReadAllBytes('C:\Users\cui\.fleetd\tray.exe')
function Has-Bytes([byte[]]$hay, [byte[]]$needle) {
  for ($i = 0; $i -le $hay.Length - $needle.Length; $i++) {
    $ok = $true
    for ($j = 0; $j -lt $needle.Length; $j++) { if ($hay[$i+$j] -ne $needle[$j]) { $ok = $false; break } }
    if ($ok) { return $true }
  }
  return $false
}
$seats = [byte[]](0xE5,0xB8,0xAD,0xE4,0xBD,0x8D)
"seats utf8: " + (Has-Bytes $b $seats)
$seats16 = [byte[]](0xC9,0xEB,0xBD,0xBB)
"seats utf16le: " + (Has-Bytes $b $seats16)
$attach = [Text.Encoding]::ASCII.GetBytes("attach")
"attach ascii: " + (Has-Bytes $b $attach)
$more = [byte[]](0xE2,0x80,0xA6)
"ellipsis utf8: " + (Has-Bytes $b $more)
