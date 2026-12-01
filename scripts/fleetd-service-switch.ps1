# fleetd-service-switch.ps1 — switch cuihaitao from scheduled task to a real SCM service.
# Runs ON the Windows host, locally (pushed via fleetd host put + host run).
# Steps: stop task+process, delete old FleetD task, sc create with --service,
# failure recovery, start, verify RUNNING + session 0, then restart tray task.

$ErrorActionPreference = 'Stop'
Write-Host '=== 1. stop old faces ==='
schtasks /End /TN FleetD 2>$null | Out-Null
Stop-Process -Name fleetd -Force -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2

Write-Host '=== 2. delete the scheduled-task face ==='
schtasks /Delete /TN FleetD /F 2>$null | Out-Null

Write-Host '=== 3. register the SCM service (binPath carries --service) ==='
$exe = "$env:USERPROFILE\.fleetd\fleetd.exe"
if (-not (Test-Path $exe)) { throw "fleetd.exe missing at $exe" }
sc.exe create FleetD binPath= "\"$exe\" serve --service" start= auto DisplayName= "fleetd flagship service"
sc.exe failure FleetD reset= 86400 actions= restart/5000

Write-Host '=== 4. start ==='
sc.exe start FleetD

Write-Host '=== 5. verify ==='
Start-Sleep -Seconds 3
$svc = sc.exe query FleetD
$svc | Out-String | Write-Host
if ($svc -notmatch 'RUNNING') { throw 'FleetD service is not RUNNING' }

Write-Host '--- session check: must be 0 (services session, no desktop) ---'
$proc = Get-Process fleetd -ErrorAction Stop
$proc.SessionId | ForEach-Object {
    if ($_ -ne 0) { throw "fleetd.exe running in session $_, expected 0" }
}
Write-Host "fleetd pid $($proc.Id) session $($proc.SessionId) OK"

Write-Host '=== 6. tray back into the user session ==='
schtasks /Run /TN FleetDTray | Out-Null

Write-Host '=== ALL OK: FleetD is now a real SCM service, auto-start, restart-on-failure, no terminal ==='