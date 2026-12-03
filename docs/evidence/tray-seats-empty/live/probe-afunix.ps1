$ErrorActionPreference = 'Continue'
try {
  $sock = New-Object System.Net.Sockets.Socket([System.Net.Sockets.AddressFamily]::Unix, [System.Net.Sockets.SocketType]::Stream, [System.Net.Sockets.ProtocolType]::Unspecified)
  $ep = [System.Net.Sockets.UnixDomainSocketEndPoint]::new('C:\ProgramData\fleetd\flagship.sock')
  $sock.Connect($ep)
  "connected"
  $bytes = [Text.Encoding]::ASCII.GetBytes("health`n")
  [void]$sock.Send($bytes)
  $buf = New-Object byte[] 262144
  $ms = New-Object System.IO.MemoryStream
  $sock.ReceiveTimeout = 5000
  try { while ($true) { $n = $sock.Receive($buf); if ($n -le 0) { break }; $ms.Write($buf, 0, $n) } } catch { "recv end: " + $_.Exception.Message }
  $answer = [Text.Encoding]::UTF8.GetString($ms.ToArray())
  "len=" + $answer.Length
  $m = [regex]::Matches($answer, '"seat"\s*:'); "seats=" + $m.Count
  $head = $answer.Substring(0, [Math]::Min(180, $answer.Length)); $head
} catch { "EXC " + $_.Exception.Message }
