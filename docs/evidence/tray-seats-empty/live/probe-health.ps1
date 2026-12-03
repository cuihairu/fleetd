$ErrorActionPreference = 'Continue'
try {
  $p = New-Object System.IO.Pipes.NamedPipeClientStream('.', 'flagship', [System.IO.Pipes.PipeDirection]::InOut)
  $p.Connect(4000)
  $req = "GET /v1/health HTTP/1.1`r`nHost: local`r`nConnection: close`r`n`r`n"
  $b = [Text.Encoding]::ASCII.GetBytes($req)
  $p.Write($b, 0, $b.Length); $p.Flush()
  $r = New-Object System.IO.StreamReader($p)
  $task = $r.ReadToEndAsync()
  if ($task.Wait(10000)) { $answer = $task.Result } else { $answer = "READTIMEOUT" }
  [IO.File]::WriteAllText('C:\Users\cui\.fleetd\shots\pipe-health.txt', $answer)
  "len=" + $answer.Length
  $m = [regex]::Matches($answer, '"seat"\s*:')
  "seats=" + $m.Count
  $hdr = ($answer -split "`r`n")[0]
  $hdr
} catch { "EXC " + $_.Exception.Message }
