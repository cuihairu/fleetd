# TOOLENV-001: toolchain scanner for Windows hosts.
# Emits one `TOOL|version|path|detail` line per probed toolchain. Runs with no
# argument through `fleetd host ps1 -f scan-toolenv.ps1` and is harmless to
# re-run: a tool the scanner cannot find reports an empty version.
# Output is pipe-delimited on purpose: the collector splits on '|' only, so
# any other character in a version string is safe.

$ErrorActionPreference = 'SilentlyContinue'
$OutputEncoding = [System.Text.Encoding]::UTF8
$ProgressPreference = 'SilentlyContinue'

function Emit($tool, $version, $path, $detail) {
    $t = if ($tool) { $tool } else { '' }
    $v = if ($version) { $version.ToString() } else { '' }
    $p = if ($path) { [string]$path } else { '' }
    $d = if ($detail) { [string]$detail } else { '' }
    # Sanitize: pipes and newlines would corrupt the frame contract.
    $v = $v.Replace('|', ' ').Replace("`r", ' ').Replace("`n", ' ').Trim()
    $p = $p.Replace('|', ' ').Replace("`r", ' ').Replace("`n", ' ').Trim()
    $d = $d.Replace('|', ' ').Replace("`r", ' ').Replace("`n", ' ').Trim()
    Write-Output "$t|$v|$p|$d"
}

function CmdVersion($tool, $exe, $args, $versionRe) {
    $ver = ''
    $bin = ''
    if (Get-Command $exe -ErrorAction SilentlyContinue) {
        $bin = (Get-Command $exe).Source
        $out = & $exe $args 2>&1 | Out-String
        if ($versionRe -and $out -match $versionRe) { $ver = $Matches[1] }
        elseif ($out) { $ver = ($out.Trim().Split("`n")[0].Trim()) }
    }
    Emit $tool $ver $bin ''
}

function PackageVersion($name) {
    $ver = ''
    $loc = ''
    # The DevEco Studio MSI writes into the Uninstall registry keys under
    # 'Huawei' and carries DisplayVersion, so registry beats a guessed path.
    $key = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
                            'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*' `
        -ErrorAction SilentlyContinue |
        Where-Object { $_.DisplayName -like "*${name}*" } |
        Select-Object -First 1
    if ($key) {
        $ver = [string]$key.DisplayVersion
        $loc = [string]$key.InstallLocation
    }
    return [pscustomobject]@{ Version = $ver; Path = $loc }
}

# --- Toolchain probes -------------------------------------------------------

# DevEco Studio: the HarmonyOS SDK, hvigor and hdc all hang off this install.
$deveco = PackageVersion 'DevEco Studio'
Emit 'deveco' ($(if ($deveco) { $deveco.Version })) ($(if ($deveco) { $deveco.Path })) ''

# hdc = the HarmonyOS device console (adb equivalent), the actual handle a
# test run grabs to push an app and read its console log.
CmdVersion 'hdc' 'hdc' @('-v') '^version\s+([\d.]+)'

# Node drives the ArkTS/ets tooling and any packaged web tooling.
CmdVersion 'node' 'node' @('-v') '^v([\d.]+)'

# Rust toolchain for native builds.
CmdVersion 'rustc' 'rustc' @('--version') '^rustc\s+([\d.]+)'
CmdVersion 'cargo' 'cargo' @('--version') '^cargo\s+([\d.]+)'

# Python.
CmdVersion 'python' 'python' @('--version') '^(\d+\.\d+\.\d+)'

# Android Studio, kept for parity with the rest of the fleet facts.
$studio = PackageVersion 'Android Studio'
Emit 'android-studio' ($(if ($studio) { $studio.Version })) ($(if ($studio) { $studio.Path })) ''

# SDK locations the Harmony build needs to exist on disk to be usable.
$roots = @(
    "$env:LOCALAPPDATA\Huawei",
    'D:\Huawei',
    'D:\HarmonyOS-NEXT-SDK',
    "$env:ProgramFiles\Huawei",
    'D:\Program Files\Huawei'
)
$sdkHit = $null
foreach ($r in $roots) {
    if (Test-Path $r) { $sdkHit = $r; break }
}
Emit 'deveco-sdk' '' ([string]$sdkHit) ''

# Git, present on every build node and cheap to assert.
CmdVersion 'git' 'git' @('--version') '^git version\s+([\d.]+)'