//! Fact collection: probe hosts for installed tools, container daemon
//! states, host carriers, and PVE capacity.
//!
//! Probes are read-only shell one-liners run locally or over ssh. Failures
//! are honest: a missing tool simply doesn't appear; an unreachable host
//! yields an offline marker; a CLI without a running daemon yields an
//! offline daemon row. Nothing here installs anything.
//!
//! OS routing (FLEETD-RES-002): Linux/macOS hosts run bash one-liners;
//! Windows hosts get ONE PowerShell script shipped over the ssh file channel
//! (`scp` + `powershell -File`) — never bash syntax on Windows. That branch
//! fixed the openclaw offline mislabel (bash probes on a Windows box always
//! failed, so the host row said "unreachable").
//!
//! The parsing faces are pure functions (unit-testable without any box):
//! `parse_windows_output`, `daemon_verdict`, `classify_carrier_linux`,
//! `classify_carrier_windows`, `pve_verdict`, `normalize_runtime`.

use anyhow::Result;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::device_caps;
use store::resources::{set_caps, upsert, DeviceState, ResourceKind};

/// Host OS flavor deciding which command syntax a probe uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Linux,
    Windows,
    MacOs,
}

impl HostOs {
    /// Parse the config `os` field ("linux"/"windows"/"macos"). Unknown → None.
    pub fn from_config(s: &str) -> Option<HostOs> {
        match s.to_ascii_lowercase().as_str() {
            "linux" => Some(HostOs::Linux),
            "windows" => Some(HostOs::Windows),
            "macos" | "mac" | "darwin" => Some(HostOs::MacOs),
            _ => None,
        }
    }
}

/// The resource-probe registry: hosts the default sweep covers. openclaw and
/// imac are Windows boxes (PowerShell channel); the rest run bash. Mirrors
/// the fleet inventory in the fleet-load-dispatch skill.
pub const FLEET_HOSTS: &[(&str, HostOs)] = &[
    ("local", HostOs::Linux),
    ("work-runner", HostOs::Linux),
    ("openclaw", HostOs::Windows),
    ("imac", HostOs::Windows),
];

/// The PVE endpoint (kind=vm,name=pve). vm:pve is the only VM provider
/// (user decision 2026-11-28: vagrant is retiring, openstack has no infra).
pub const PVE_HOST: &str = "shanghai-pve";

/// Default sweep targets: registry hosts + the PVE endpoint.
pub fn registry_hosts() -> Vec<String> {
    let mut v: Vec<String> = FLEET_HOSTS.iter().map(|(n, _)| n.to_string()).collect();
    v.push(PVE_HOST.to_string());
    v
}

/// How long one probe command may run before it is killed
/// (PROBE-ADB-TIMEOUT). A wedged emulator makes `adb shell getprop` block
/// forever; `output()` would wait with it and take the sweep — and `cargo
/// test` — down for as long as the emulator stays wedged (42 minutes once).
/// ssh's ConnectTimeout is 8 s, so the default leaves room for the remote
/// command. `FLEETD_PROBE_TIMEOUT_SECS` overrides it.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long one probe *script* may run before it is killed
/// (PROBE-SCRIPT-DEADLINE). The file-channel faces (`run_bash_script`,
/// `run_ps1_script`) ship discovery scripts that are legitimately slower
/// than a one-line probe — `docker info`, `wsl --status`, a compiler
/// `--version` sweep on a loaded box — so they get their own, wider cap;
/// the transport steps around them (scp, the cleanup ssh) stay on
/// `PROBE_TIMEOUT`. `FLEETD_PROBE_SCRIPT_TIMEOUT_SECS` overrides it.
pub const SCRIPT_TIMEOUT: Duration = Duration::from_secs(120);

/// The deadline a probe uses: the env override when it parses to a positive
/// number of seconds, the default otherwise.
pub fn probe_timeout() -> Duration {
    timeout_from(std::env::var("FLEETD_PROBE_TIMEOUT_SECS").ok().as_deref())
}

/// `probe_timeout`'s parsing, kept off the environment so the tests cover
/// it without set_var (which races in parallel tests).
fn timeout_from(secs: Option<&str>) -> Duration {
    timeout_from_secs(secs, PROBE_TIMEOUT)
}

/// The deadline a probe script uses (`script_timeout`'s env override).
pub fn script_timeout() -> Duration {
    timeout_from_secs(
        std::env::var("FLEETD_PROBE_SCRIPT_TIMEOUT_SECS").ok().as_deref(),
        SCRIPT_TIMEOUT,
    )
}

/// `secs` as a positive number of seconds, else `default`.
fn timeout_from_secs(secs: Option<&str>, default: Duration) -> Duration {
    secs.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// Run a probe command locally or over ssh under the default deadline.
/// Returns stdout (trimmed) or None — on failure, empty output, or timeout.
fn probe(host: &str, remote_cmd: &str) -> Option<String> {
    probe_with(host, remote_cmd, probe_timeout())
}

/// `probe` with an explicit deadline (tests and the adb face pass their own).
fn probe_with(host: &str, remote_cmd: &str, deadline: Duration) -> Option<String> {
    let mut cmd = if host == "local" {
        let mut c = Command::new("bash");
        c.arg("-c").arg(remote_cmd);
        c
    } else {
        let mut c = Command::new("ssh");
        c.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
            .arg(remote_cmd);
        c
    };
    let out = match run_with_deadline(&mut cmd, deadline) {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            eprintln!(
                "fleetd probe: {host}: `{remote_cmd}` timed out after {}s, killed",
                deadline.as_secs()
            );
            return None;
        }
        Err(_) => return None,
    };
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// `Command::output()` under a deadline. Same shape as the exec face's
/// runner (`fleetd_core::hostexec`, kept in step by hand rather than by a
/// dependency — the probe crate stays free of the mesh transport): the
/// child gets its own process group, stdout/stderr are drained on pump
/// threads while it runs so a chatty child cannot block on a full pipe,
/// exit is polled, and on the deadline the whole group is killed — `bash -c`
/// forks its command, and killing only the shell leaves the grandchild
/// holding the pipes. A timeout is `ErrorKind::TimedOut`.
pub fn run_with_deadline(cmd: &mut Command, deadline: Duration) -> std::io::Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    fn drain<R: std::io::Read + Send + 'static>(
        pipe: Option<R>,
    ) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    }
    let pumps = [drain(child.stdout.take()), drain(child.stderr.take())];
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                kill_group(&mut child);
                // Killing closes the pipes, so the pumps reach EOF; join
                // them so no thread outlives the call.
                for p in pumps {
                    let _ = p.join();
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("timed out after {} ms", deadline.as_millis()),
                ));
            }
            Err(e) => {
                kill_group(&mut child);
                for p in pumps {
                    let _ = p.join();
                }
                return Err(e);
            }
        }
    };
    let mut buffers = pumps.into_iter().map(|p| p.join().unwrap_or_default());
    let stdout = buffers.next().unwrap_or_default();
    let stderr = buffers.next().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// `run_with_deadline` for the script faces: `None` on failure or timeout,
/// the timeout logged and otherwise treated exactly like an unreachable
/// host (the sweep keeps going, that host reads as not probed).
fn run_capped(cmd: &mut Command, deadline: Duration, what: &str) -> Option<Output> {
    match run_with_deadline(cmd, deadline) {
        Ok(out) => Some(out),
        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
            eprintln!(
                "fleetd probe: {what} timed out after {}s, killed",
                deadline.as_secs()
            );
            None
        }
        Err(_) => None,
    }
}

/// Kill the child's whole process group (it was spawned as leader), then
/// the child itself and reap it. Best effort on every platform.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill")
            .args(["-KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runtime name normalization over the user-ratified enum (2026-11-28):
/// docker | podman | nerdctl(containerd) | incus(lxd). Aliases map onto the
/// canonical label; rejected runtimes (vagrant/openstack) normalize to None.
pub fn normalize_runtime(s: &str) -> Option<&'static str> {
    match s
        .to_ascii_lowercase()
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
    {
        "docker" => Some("docker"),
        "podman" => Some("podman"),
        "nerdctl" | "containerd" => Some("nerdctl(containerd)"),
        "incus" | "lxd" => Some("incus(lxd)"),
        _ => None,
    }
}

/// Known tool probes (Linux/macOS bash syntax): (resource name, command).
/// Detail = first line of stdout. Windows hosts keep their own command
/// table inside WIN_PROBE_PS1 (`go version` has no --version flag there).
const TOOL_PROBES: &[(&str, &str)] = &[
    ("cargo", "cargo --version"),
    ("rustc", "rustc --version"),
    ("node", "node --version"),
    ("pnpm", "pnpm --version"),
    ("go", "go version"),
    ("python3", "python3 --version"),
    ("adb", "adb version | head -1"),
    ("dotnet", "dotnet --version"),
    ("docker", "docker --version"),
    ("claude", "claude --version"),
    ("git", "git --version"),
    ("gh", "gh --version"),
    ("podman", "podman --version"),
    ("nerdctl", "nerdctl --version"),
    ("incus", "incus --version"),
];

/// Probe one host for installed tools (Linux/macOS path), upserting facts
/// into the ledger. Returns the names found (daemon probing reuses this set
/// to decide whether a daemon row is meaningful).
pub fn probe_tools(c: &rusqlite::Connection, host: &str) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for (name, cmd) in TOOL_PROBES {
        if let Some(detail) = probe(host, cmd) {
            let detail: String = detail
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(60)
                .collect();
            upsert(
                c,
                ResourceKind::Tool,
                host,
                name,
                &detail,
                DeviceState::Online,
                "",
            )?;
            found.push((*name).to_string());
        }
    }
    Ok(found)
}

/// Container daemon-state verdict from a `info --format '{{.ServerVersion}}'`
/// probe. A CLI version string alone proves nothing about the service —
/// this is the online/offline decision point (FLEETD-RES-002): only a
/// version-looking answer marks the daemon online.
pub fn daemon_verdict(info_out: Option<&str>) -> (DeviceState, String) {
    match info_out {
        Some(v)
            if v.chars()
                .next()
                .map(|c| c.is_ascii_digit())
                .unwrap_or(false) =>
        {
            let first = v.lines().next().unwrap_or("").trim().to_string();
            (DeviceState::Online, first)
        }
        _ => (DeviceState::Offline, "daemon unreachable".to_string()),
    }
}

/// Probe container daemon state for a Linux/macOS host. Scope is docker +
/// podman (user-ratified); podman has the `version --format` fallback
/// because its info template differs across releases. Emits one
/// `<runtime>-daemon` tool row (online + server version / offline).
fn probe_daemons(c: &rusqlite::Connection, host: &str, tools_found: &[String]) -> Result<()> {
    for rt in ["docker", "podman"] {
        // No CLI on the host → no daemon row (nothing to judge).
        if !tools_found.iter().any(|t| t == rt) {
            continue;
        }
        let mut out = probe(
            host,
            &format!("{rt} info --format '{{{{.ServerVersion}}}}'"),
        );
        if out.is_none() && rt == "podman" {
            out = probe(host, "podman version --format '{{.Server.Version}}'");
        }
        let (state, detail) = daemon_verdict(out.as_deref());
        upsert(
            c,
            ResourceKind::Tool,
            host,
            &format!("{rt}-daemon"),
            &detail,
            state,
            "",
        )?;
    }
    Ok(())
}

/// Carrier classification for Linux hosts (pure). /proc/version containing
/// "microsoft" (any case) = WSL2; otherwise an /etc/os-release PRETTY_NAME
/// proves native-linux. Returns (carrier, evidence) — evidence goes into
/// the row detail. macOS stays enum-reserved (orbstack/colima unimplemented
/// until a Mac joins the fleet).
pub fn classify_carrier_linux(
    proc_version: Option<&str>,
    os_pretty: Option<&str>,
) -> Option<(String, String)> {
    if let Some(pv) = proc_version {
        if pv.to_ascii_lowercase().contains("microsoft") {
            let evidence: String = pv.chars().take(80).collect();
            return Some(("wsl2".to_string(), evidence));
        }
    }
    os_pretty.map(|p| ("native-linux".to_string(), p.to_string()))
}

/// Carrier classification for Windows hosts (pure): a live docker daemon on
/// Windows is Docker Desktop in practice; otherwise WSL2 when the WSL
/// feature answers; bare Windows has no carrier (None → no row).
pub fn classify_carrier_windows(wsl_ok: bool, docker_online: bool) -> Option<String> {
    if docker_online {
        Some("docker-desktop".to_string())
    } else if wsl_ok {
        Some("wsl2".to_string())
    } else {
        None
    }
}

/// Carrier probe (Linux path): /proc/version + /etc/os-release in ONE ssh
/// round trip. No carrier evidence → no row (honest absence).
fn probe_carrier_linux(c: &rusqlite::Connection, host: &str) -> Result<()> {
    let cmd =
        "head -n1 /proc/version 2>/dev/null; grep '^PRETTY_NAME=' /etc/os-release 2>/dev/null";
    let Some(out) = probe(host, cmd) else {
        return Ok(());
    };
    let mut proc_version = None;
    let mut os_pretty = None;
    for line in out.lines() {
        if let Some(p) = line.strip_prefix("PRETTY_NAME=") {
            os_pretty = Some(p.trim_matches('"').to_string());
        } else if !line.trim().is_empty() {
            proc_version = Some(line.to_string());
        }
    }
    if let Some((carrier, evidence)) =
        classify_carrier_linux(proc_version.as_deref(), os_pretty.as_deref())
    {
        upsert(
            c,
            ResourceKind::Tool,
            host,
            "carrier",
            &format!("{carrier} ({evidence})"),
            DeviceState::Online,
            "",
        )?;
    }
    Ok(())
}

/// The one PowerShell probe script (Windows branch). Shipped as a FILE over
/// the scp channel and run with `powershell -File` — inline
/// `powershell -Command` quoting over ssh is a known failure shape
/// (selfupdate lessons: scripts go through files). Emits a TAB-separated
/// line protocol parsed by `parse_windows_output`:
///   TOOL\t<name>\t<detail>
///   HOST\twindows\t<cpus>\t<memG>\t<diskG free>\t<caption>
///   WSL\t0|1
///   DAEMON\t<runtime>\tonline|offline\t<server version when online>
const WIN_PROBE_PS1: &str = r#"$ErrorActionPreference = 'Continue'
$lines = New-Object System.Collections.Generic.List[string]
$specs = [ordered]@{
  'cargo' = '--version'; 'rustc' = '--version'; 'node' = '--version'
  'pnpm' = '--version'; 'go' = 'version'; 'python' = '--version'
  'adb' = 'version'; 'dotnet' = '--version'; 'docker' = '--version'
  'claude' = '--version'; 'git' = '--version'; 'gh' = '--version'
  'podman' = '--version'; 'nerdctl' = '--version'; 'incus' = '--version'
}
foreach ($t in $specs.Keys) {
  $c = Get-Command $t -ErrorAction SilentlyContinue
  if ($null -ne $c) {
    $v = ''
    try { $v = (Invoke-Expression ($t + ' ' + $specs[$t]) 2>$null | Select-Object -First 1) } catch { $v = '' }
    if ($null -eq $v) { $v = '' }
    $v = ($v | Out-String).Trim()
    if ($v -eq '') { $v = $c.Source }
    $lines.Add("TOOL`t$t`t$v")
  }
}
$cs = Get-CimInstance Win32_ComputerSystem
$os = Get-CimInstance Win32_OperatingSystem
$disk = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='C:'"
$cpus = $cs.NumberOfLogicalProcessors
$memG = [math]::Round($cs.TotalPhysicalMemory / 1GB)
$diskG = [math]::Round($disk.FreeSpace / 1GB)
$lines.Add("HOST`twindows`t$cpus`t$memG`t$diskG`t$($os.Caption)")
$wslOk = 0
try { wsl --status 2>$null | Out-Null; if ($LASTEXITCODE -eq 0) { $wslOk = 1 } } catch { $wslOk = 0 }
$lines.Add("WSL`t$wslOk")
foreach ($rt in @('docker','podman')) {
  if ($null -ne (Get-Command $rt -ErrorAction SilentlyContinue)) {
    $dv = ''
    try { $dv = (Invoke-Expression ($rt + " info --format '{{.ServerVersion}}'") 2>$null | Out-String).Trim() } catch { $dv = '' }
    if ($dv -eq '' -and $rt -eq 'podman') {
      try { $dv = (podman version --format '{{.Server.Version}}' 2>$null | Out-String).Trim() } catch { $dv = '' }
    }
    if ($dv -ne '') { $lines.Add("DAEMON`t$rt`tonline`t$dv") } else { $lines.Add("DAEMON`t$rt`toffline`t") }
  }
}
[Console]::Out.Write(($lines -join "`n") + "`n")
"#;

/// Ship one bash script to a Unix host and return stdout. Local hosts run
/// the file directly; remote hosts get the scp+ssh file channel (inline
/// multi-line scripts over ssh are a quoting hazard — same lesson as the
/// PowerShell face). Returns None when the host is unreachable, the script
/// fails, or it exceeds `script_timeout()` (PROBE-SCRIPT-DEADLINE).
pub fn run_bash_script(host: &str, script: &str) -> Option<String> {
    run_bash_script_with(host, script, script_timeout())
}

/// `run_bash_script` with an explicit script deadline (tests pass their
/// own). The transport steps around the script keep the probe deadline.
pub fn run_bash_script_with(host: &str, script: &str, deadline: Duration) -> Option<String> {
    let local = std::env::temp_dir().join(format!("fleetd-discover-{host}-{}.sh", script_seq()));
    std::fs::write(&local, script).ok()?;
    if host == "local" {
        let mut cmd = Command::new("bash");
        cmd.arg(&local);
        let out = run_capped(&mut cmd, deadline, &format!("local: bash {}", local.display()));
        let _ = std::fs::remove_file(&local);
        let out = out?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return if s.is_empty() { None } else { Some(s) };
    }
    let transport = probe_timeout();
    let mut scp = Command::new("scp");
    scp.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes"])
        .arg(&local)
        .arg(format!("{host}:fleetd-discover.sh"));
    let scp = run_capped(&mut scp, transport, &format!("{host}: scp fleetd-discover.sh"))?;
    let _ = std::fs::remove_file(&local);
    if !scp.status.success() {
        return None;
    }
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
        .args(["bash", "fleetd-discover.sh"]);
    let out = run_capped(&mut cmd, deadline, &format!("{host}: bash fleetd-discover.sh"));
    // Best-effort cleanup, also after a timeout — the file must not stay on
    // the ship; failure here must not fail the probe.
    let mut rm = Command::new("ssh");
    rm.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
        .args(["rm", "-f", "fleetd-discover.sh"]);
    let _ = run_capped(&mut rm, transport, &format!("{host}: rm fleetd-discover.sh"));
    let out = out?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Per-call suffix for the local temp script name: two probes of the same
/// host in one process (parallel tests, a profile run next to a sweep) must
/// not write over each other's file.
fn script_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Parsed facts from one Windows probe run (line protocol of WIN_PROBE_PS1).
#[derive(Debug, Default, PartialEq)]
pub struct WindowsFacts {
    /// (name, detail) tool rows.
    pub tools: Vec<(String, String)>,
    /// HOST line payload: windows\tcpus\tmemG\tdiskG\tcaption.
    pub host: Option<String>,
    /// WSL feature available on the host.
    pub wsl: bool,
    /// (runtime, online, server-version) daemon lines.
    pub daemons: Vec<(String, bool, String)>,
}

/// Pure parser for the Windows probe line protocol — the Windows branch is
/// unit-testable without a Windows box. Banner/noise lines are ignored.
pub fn parse_windows_output(out: &str) -> WindowsFacts {
    let mut f = WindowsFacts::default();
    for line in out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        match parts.first().copied() {
            Some("TOOL") if parts.len() >= 3 => {
                f.tools.push((parts[1].to_string(), parts[2].to_string()));
            }
            Some("HOST") if parts.len() >= 6 => {
                f.host = Some(parts[1..].join("\t"));
            }
            Some("WSL") if parts.len() >= 2 => f.wsl = parts[1] == "1",
            Some("DAEMON") if parts.len() >= 3 => {
                let online = parts[2] == "online";
                let ver = parts.get(3).copied().unwrap_or("").to_string();
                f.daemons.push((parts[1].to_string(), online, ver));
            }
            _ => {}
        }
    }
    f
}

/// Run the stock probe on a Windows host.
fn probe_windows(host: &str) -> Option<String> {
    run_ps1_script(host, WIN_PROBE_PS1)
}

/// Ship one PowerShell script to a Windows host through the proven file
/// channel (scp explicit filename, `powershell -File`) and return stdout.
/// The RES-DISCOVER-001 profile face reuses this for its Windows script.
/// Returns None when the host is unreachable, the script fails, or it
/// exceeds `script_timeout()` (PROBE-SCRIPT-DEADLINE).
pub fn run_ps1_script(host: &str, script: &str) -> Option<String> {
    run_ps1_script_with(host, script, script_timeout())
}

/// `run_ps1_script` with an explicit script deadline (tests pass their
/// own). The transport steps around the script keep the probe deadline.
pub fn run_ps1_script_with(host: &str, script: &str, deadline: Duration) -> Option<String> {
    let local = std::env::temp_dir().join(format!("fleetd-probe-{host}-{}.ps1", script_seq()));
    std::fs::write(&local, script).ok()?;
    let transport = probe_timeout();
    let mut scp = Command::new("scp");
    scp.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes"])
        .arg(&local)
        .arg(format!("{host}:fleetd-probe.ps1"));
    let scp = run_capped(&mut scp, transport, &format!("{host}: scp fleetd-probe.ps1"))?;
    let _ = std::fs::remove_file(&local);
    if !scp.status.success() {
        return None;
    }
    let mut cmd = Command::new("ssh");
    cmd.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
        .args([
            "powershell",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            "fleetd-probe.ps1",
        ]);
    let out = run_capped(&mut cmd, deadline, &format!("{host}: powershell fleetd-probe.ps1"));
    // Best-effort cleanup, also after a timeout — the file must not stay on
    // the ship; failure here must not fail the probe.
    let mut del = Command::new("ssh");
    del.args(["-o", "ConnectTimeout=8", "-o", "BatchMode=yes", host])
        .args(["del", "fleetd-probe.ps1"]);
    let _ = run_capped(&mut del, transport, &format!("{host}: del fleetd-probe.ps1"));
    let out = out?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Write parsed Windows facts into the ledger. Split from
/// `probe_windows_host` so the Windows branch's DB face is testable on a
/// Linux dev box. Returns the tool count.
fn store_windows_facts(
    c: &rusqlite::Connection,
    host: &str,
    facts: &WindowsFacts,
) -> Result<usize> {
    for (name, detail) in &facts.tools {
        let d: String = detail.chars().take(60).collect();
        upsert(
            c,
            ResourceKind::Tool,
            host,
            name,
            &d,
            DeviceState::Online,
            "",
        )?;
    }
    match &facts.host {
        Some(h) => {
            let d = h.split('\t').collect::<Vec<_>>().join(" · ");
            upsert(
                c,
                ResourceKind::Host,
                host,
                host,
                &d,
                DeviceState::Online,
                "",
            )?;
        }
        None => {
            // Script ran but yielded no HOST line: reachable, thin facts.
            upsert(
                c,
                ResourceKind::Host,
                host,
                host,
                "reachable (no host facts)",
                DeviceState::Online,
                "",
            )?;
        }
    }
    let docker_online = facts
        .daemons
        .iter()
        .any(|(rt, on, _)| rt == "docker" && *on);
    if let Some(carrier) = classify_carrier_windows(facts.wsl, docker_online) {
        let evidence = if docker_online {
            "docker daemon online"
        } else {
            "wsl available"
        };
        upsert(
            c,
            ResourceKind::Tool,
            host,
            "carrier",
            &format!("{carrier} ({evidence})"),
            DeviceState::Online,
            "",
        )?;
    }
    for (rt, on, ver) in &facts.daemons {
        let (state, detail) = if *on {
            (DeviceState::Online, ver.clone())
        } else {
            (DeviceState::Offline, "daemon unreachable".to_string())
        };
        upsert(
            c,
            ResourceKind::Tool,
            host,
            &format!("{rt}-daemon"),
            &detail,
            state,
            "",
        )?;
    }
    // RES-CAPS-001: Windows hosts also advertise their tool set as caps
    // (msbuild/VS on those boxes), written after the host row exists.
    let caps: Vec<String> = facts.tools.iter().map(|(n, _)| n.clone()).collect();
    set_caps(c, ResourceKind::Host, host, host, &caps)?;
    Ok(facts.tools.len())
}

/// Full probe of a Windows host through the PowerShell file channel. The
/// fix for the openclaw mislabel: a reachable Windows box now lands a
/// state=online host row with real facts instead of "unreachable".
fn probe_windows_host(c: &rusqlite::Connection, host: &str) -> Result<usize> {
    match probe_windows(host) {
        Some(out) => store_windows_facts(c, host, &parse_windows_output(&out)),
        None => {
            upsert(
                c,
                ResourceKind::Host,
                host,
                host,
                "unreachable",
                DeviceState::Offline,
                "",
            )?;
            Ok(0)
        }
    }
}

/// Resolve the adb binary for a host (RES-CAPS-001): this fleet keeps adb
/// outside PATH at the standard SDK location, so a bare `adb` probe would
/// silently report zero devices. Precedence: FLEETD_ADB env override, then
/// the SDK path for local probes, then PATH lookup for remote hosts (their
/// own PATH is their business).
fn adb_bin(host: &str) -> String {
    if let Ok(p) = std::env::var("FLEETD_ADB") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    const SDK_ADB: &str = "/home/cui/Android/sdk/platform-tools/adb";
    if host == "local" && std::path::Path::new(SDK_ADB).exists() {
        return SDK_ADB.to_string();
    }
    "adb".to_string()
}

/// Parse a full `adb shell getprop` dump: lines shaped
/// `[ro.serialno]: [value]` → (key, value) pairs. Multi-word values are
/// preserved; unparseable lines are skipped honestly.
fn parse_getprop(dump: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in dump.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix('[') else {
            continue;
        };
        let Some((key, value)) = rest.split_once("]: [") else {
            continue;
        };
        let value = value.strip_suffix(']').unwrap_or(value);
        out.push((key.trim().to_string(), value.trim().to_string()));
    }
    out
}

/// Pick the profile-relevant properties out of a parsed getprop dump
/// (RES-CAPS-001 field list). Missing props stay None — the profile
/// builder fills empty strings, the JSON shape stays stable.
fn props_from_getprop(props: &[(String, String)]) -> device_caps::DeviceProps {
    let get = |key: &str| -> Option<String> {
        props
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    device_caps::DeviceProps {
        serialno: get("ro.serialno"),
        qemu: get("ro.kernel.qemu"),
        hardware: get("ro.hardware"),
        platform: get("ro.board.platform"),
        model: get("ro.product.model"),
        vendor: get("ro.product.manufacturer"),
        abi: get("ro.product.cpu.abi"),
        abilist: get("ro.product.cpu.abilist"),
        android: get("ro.build.version.release"),
    }
}

/// Probe adb devices on a host (local or remote). Each device becomes a
/// `device` resource: name = adb serial. Online devices get the structured
/// profile JSON as detail plus capability tags (android / android-real|emu
/// / android-<arch>); offline devices keep their previous profile with the
/// status flipped to offline (spec: offline devices keep their old profile).
pub fn probe_adb_devices(c: &rusqlite::Connection, host: &str) -> Result<usize> {
    let adb = adb_bin(host);
    probe_adb_devices_with(c, host, &adb, probe_timeout())
}

/// `probe_adb_devices` with the adb binary and the per-command deadline
/// passed in: tests drive it with a fake adb and a short deadline instead
/// of touching FLEETD_ADB / the timeout env (set_var races in parallel
/// tests). Every adb call runs under `deadline`, so a wedged emulator's
/// `shell getprop` costs `deadline`, not the sweep.
pub fn probe_adb_devices_with(
    c: &rusqlite::Connection,
    host: &str,
    adb_bin: &str,
    deadline: Duration,
) -> Result<usize> {
    let mut found = 0;
    let adb = adb_bin;
    // adb devices -l output: serial device product:model:... device:...
    if let Some(out) = probe_with(host, &format!("{adb} devices -l 2>/dev/null"), deadline) {
        for line in out.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }
            let serial = parts[0];
            let usb_state = parts[1]; // device | offline | unauthorized
            let state = if usb_state == "device" {
                DeviceState::Online
            } else {
                DeviceState::Offline
            };
            // offline/unauthorized: read the previous detail BEFORE the
            // upsert overwrites it, so the old profile can be preserved.
            let previous: Option<String> = if state == DeviceState::Online {
                None
            } else {
                c.query_row(
                    "SELECT detail FROM resources WHERE kind='device' AND host=?1 AND name=?2",
                    rusqlite::params![host, serial],
                    |r| r.get(0),
                )
                .ok()
            };
            let detail: String = if state == DeviceState::Online {
                // One full getprop dump per device: the profile is the
                // detail (structured, spec-shaped JSON), caps ride along.
                match probe_with(host, &format!("{adb} -s {serial} shell getprop 2>/dev/null"), deadline) {
                    Some(dump) => {
                        let mut profile = device_caps::profile_from(
                            &props_from_getprop(&parse_getprop(&dump)),
                            serial,
                        );
                        // RES-DISCOVER-001 1a3: top third-party packages.
                        if let Some(pkgs) = probe_with(
                            host,
                            &format!("{adb} -s {serial} shell pm list packages -3 2>/dev/null | head -20"),
                            deadline,
                        ) {
                            profile.apps = pkgs
                                .lines()
                                .filter_map(|l| l.strip_prefix("package:"))
                                .map(str::to_string)
                                .collect();
                        }
                        serde_json::to_string(&profile).unwrap_or_else(|_| "android".to_string())
                    }
                    None => {
                        // Present but getprop failed: keep the plain fact.
                        "android (device, getprop failed)".to_string()
                    }
                }
            } else {
                match previous
                    .as_deref()
                    .and_then(|prev| device_caps::merge_offline(prev, serial))
                    .and_then(|p| serde_json::to_string(&p).ok())
                {
                    Some(j) => j,
                    None => format!("android ({usb_state})"),
                }
            };
            upsert(c, ResourceKind::Device, host, serial, &detail, state, "")?;
            // Caps land after the upsert: on first sighting the row only
            // exists from here on, and set_caps must find it.
            if let Ok(profile) = serde_json::from_str::<device_caps::DeviceProfile>(&detail) {
                let mut caps = device_caps::device_caps(&profile);
                caps.extend(device_caps::app_caps_from_packages(&profile.apps));
                set_caps(c, ResourceKind::Device, host, serial, &caps)?;
            }
            found += 1;
        }
    }
    Ok(found)
}

/// Snapshot host live resources (cpu cores, mem, disk) into the resources
/// table as a `host` row (detail carries the sample).
pub fn probe_host_resources(c: &rusqlite::Connection, host: &str) -> Result<()> {
    let cmd = "nproc; free -g | awk '/^Mem/{print $2\"G mem, \"$7\"G avail\"}'; df -h / | awk 'NR==2{print $4\" free on /\"}'";
    let detail = match probe(host, cmd) {
        Some(s) => s.replace('\n', " · "),
        None => {
            // unreachable: record offline honestly (Windows hosts are routed
            // to the PowerShell branch before this point)
            upsert(
                c,
                ResourceKind::Host,
                host,
                host,
                "unreachable or probe failed",
                DeviceState::Offline,
                "",
            )?;
            return Ok(());
        }
    };
    let state = if detail.contains("unreachable") {
        DeviceState::Offline
    } else {
        DeviceState::Online
    };
    upsert(c, ResourceKind::Host, host, host, &detail, state, "")
        .map_err(|e| anyhow::anyhow!("upsert host: {e}"))?;
    Ok(())
}

/// PVE endpoint verdict (pure). pveversion answering = node online; detail
/// carries the VM/LXC counts rendered by the summary as vm:pve=2vm+2lxc.
/// Counts that fail to parse render as "?" — never a fabricated zero.
pub fn pve_verdict(
    version: Option<&str>,
    qm: Option<&str>,
    pct: Option<&str>,
) -> (DeviceState, String) {
    let count = |s: Option<&str>| -> String {
        match s.and_then(|s| s.trim().parse::<usize>().ok()) {
            Some(n) => n.to_string(),
            None => "?".to_string(),
        }
    };
    match version {
        Some(v) if v.starts_with("pve-manager") => {
            let short = v.split_whitespace().next().unwrap_or(v);
            (
                DeviceState::Online,
                format!("vm{}/lxc{} ({})", count(qm), count(pct), short),
            )
        }
        _ => (DeviceState::Offline, "unreachable".to_string()),
    }
}

/// PVE endpoint probe (vm:pve — the only VM provider, user decision
/// 2026-11-28). One row kind=vm,name=pve, detail "vm<N>/lxc<N>
/// (pve-manager/…)". Returns the verdict for CLI printing.
pub fn probe_pve(c: &rusqlite::Connection, host: &str) -> Result<(DeviceState, String)> {
    let ver = probe(host, "pveversion");
    let qm = probe(host, "qm list 2>/dev/null | tail -n +2 | wc -l");
    let pct = probe(host, "pct list 2>/dev/null | tail -n +2 | wc -l");
    let (state, detail) = pve_verdict(ver.as_deref(), qm.as_deref(), pct.as_deref());
    upsert(c, ResourceKind::Vm, host, "pve", &detail, state, "")?;
    Ok((state, detail))
}

/// Probe everything for one host (tools + daemons + carrier + adb devices +
/// host resources), routed by OS. Returns (tools, devices).
pub fn probe_all(c: &rusqlite::Connection, host: &str, os: HostOs) -> Result<(usize, usize)> {
    match os {
        HostOs::Windows => {
            let tools = probe_windows_host(c, host)?;
            Ok((tools, 0))
        }
        HostOs::Linux | HostOs::MacOs => {
            let names = probe_tools(c, host)?;
            let devices = probe_adb_devices(c, host)?;
            probe_daemons(c, host, &names)?;
            probe_carrier_linux(c, host)?;
            probe_host_resources(c, host)?;
            // RES-CAPS-001: host caps = the tools this sweep answered with
            // (after the host row exists — first sweep included).
            set_caps(c, ResourceKind::Host, host, host, &names)?;
            Ok((names.len(), devices))
        }
    }
}

/// Probe an explicit host list (or the registry when the list is the
/// default sweep). Registry hosts carry their OS routing; the PVE endpoint
/// gets the vm:pve probe; unknown names fall back to the Linux path.
pub fn probe_fleet(c: &rusqlite::Connection, hosts: &[String]) -> Result<()> {
    for h in hosts {
        if h == PVE_HOST {
            let _ = probe_pve(c, h);
            continue;
        }
        let os = FLEET_HOSTS
            .iter()
            .find(|(n, _)| n == h)
            .map(|(_, os)| *os)
            .unwrap_or(HostOs::Linux);
        let _ = probe_all(c, h, os);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;

    // ---- runtime normalization (user-ratified enum) ----

    #[test]
    fn runtime_normalization_covers_ratified_enum() {
        assert_eq!(normalize_runtime("docker"), Some("docker"));
        assert_eq!(normalize_runtime("podman"), Some("podman"));
        assert_eq!(normalize_runtime("containerd"), Some("nerdctl(containerd)"));
        assert_eq!(normalize_runtime("nerdctl"), Some("nerdctl(containerd)"));
        assert_eq!(normalize_runtime("lxd"), Some("incus(lxd)"));
        assert_eq!(normalize_runtime("incus"), Some("incus(lxd)"));
        // rejected providers normalize to nothing
        assert_eq!(normalize_runtime("vagrant"), None);
        assert_eq!(normalize_runtime("openstack"), None);
        // the tool table actually carries the three added runtimes
        for rt in ["podman", "nerdctl", "incus"] {
            assert!(
                TOOL_PROBES.iter().any(|(n, _)| *n == rt),
                "TOOL_PROBES missing {rt}"
            );
        }
    }

    // ---- daemon state: version string != service running ----

    #[test]
    fn daemon_verdict_online_offline() {
        assert_eq!(
            daemon_verdict(Some("29.7.2")),
            (DeviceState::Online, "29.7.2".to_string())
        );
        assert_eq!(
            daemon_verdict(Some("5.6.1\n")),
            (DeviceState::Online, "5.6.1".to_string())
        );
        assert_eq!(daemon_verdict(None).0, DeviceState::Offline);
        assert_eq!(daemon_verdict(Some("")).0, DeviceState::Offline);
        // warning prose on stdout is not a server version → offline
        assert_eq!(
            daemon_verdict(Some("Cannot connect")).0,
            DeviceState::Offline
        );
    }

    // ---- Windows branch: line-protocol parse + ledger face ----

    #[test]
    fn windows_branch_parses_line_protocol() {
        let out = "TOOL\tgit\tgit version 2.47.1.windows.1\n\
                   TOOL\tclaude\t2.0.76 (Claude Code)\n\
                   HOST\twindows\t8\t16\t120\tMicrosoft Windows 11 Pro\n\
                   WSL\t1\n\
                   DAEMON\tdocker\toffline\t\n\
                   some banner noise\n";
        let f = parse_windows_output(out);
        assert_eq!(f.tools.len(), 2);
        assert_eq!(
            f.tools[0],
            (
                "git".to_string(),
                "git version 2.47.1.windows.1".to_string()
            )
        );
        assert!(f.wsl);
        assert_eq!(
            f.daemons,
            vec![("docker".to_string(), false, String::new())]
        );
        assert!(
            f.host
                .as_deref()
                .unwrap_or("")
                .starts_with("windows\t8\t16\t120"),
            "host line keeps cpus/mem/disk/caption: {:?}",
            f.host
        );
        // carrier decision matrix on windows
        assert_eq!(classify_carrier_windows(f.wsl, false), Some("wsl2".into()));
        assert_eq!(
            classify_carrier_windows(f.wsl, true),
            Some("docker-desktop".into())
        );
        assert_eq!(classify_carrier_windows(false, false), None);
    }

    #[test]
    fn windows_facts_upsert_online_host_not_mislabel() {
        // The openclaw fix at the DB face: a reachable Windows box lands a
        // state=online host row plus tool/daemon/carrier rows.
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        let facts = parse_windows_output(
            "TOOL\tgit\tgit version 2.47\n\
             TOOL\tcargo\tcargo 1.88\n\
             HOST\twindows\t8\t16\t120\tMicrosoft Windows 11 Pro\n\
             WSL\t0\n\
             DAEMON\tdocker\tonline\t27.5.1\n",
        );
        let tools = store_windows_facts(&c, "openclaw", &facts).unwrap();
        assert_eq!(tools, 2);
        let rows = store::resources::query(&c, None, Some("openclaw")).unwrap();
        let host = rows.iter().find(|r| r.kind == "host").unwrap();
        assert_eq!(
            host.state, "online",
            "no offline mislabel on reachable windows"
        );
        let daemon = rows.iter().find(|r| r.name == "docker-daemon").unwrap();
        assert_eq!(daemon.state, "online");
        assert_eq!(daemon.detail, "27.5.1");
        let carrier = rows.iter().find(|r| r.name == "carrier").unwrap();
        assert!(
            carrier.detail.starts_with("docker-desktop"),
            "docker online beats wsl flag: {}",
            carrier.detail
        );
    }

    // ---- carrier classification (Linux face) ----

    #[test]
    fn carrier_classification_linux() {
        // WSL2 kernel string beats os-release
        let (v, _) = classify_carrier_linux(
            Some("Linux version 5.15.167.4-microsoft-standard-WSL2 (x86_64)"),
            Some("Ubuntu 22.04.5 LTS"),
        )
        .unwrap();
        assert_eq!(v, "wsl2");
        let (v, ev) = classify_carrier_linux(
            Some("Linux version 6.8.0-44-generic"),
            Some("Ubuntu 26.04.1 LTS"),
        )
        .unwrap();
        assert_eq!(v, "native-linux");
        assert_eq!(ev, "Ubuntu 26.04.1 LTS");
        // bare kernel without os-release → no carrier row
        assert_eq!(
            classify_carrier_linux(Some("Linux version 6.8"), None),
            None
        );
        assert_eq!(classify_carrier_linux(None, None), None);
    }

    // ---- PVE collection (mocked output) ----

    #[test]
    fn pve_collection_mock() {
        let (s, d) = pve_verdict(
            Some("pve-manager/8.4.14 (running kernel: 6.8.4-2-pve)"),
            Some("2"),
            Some("2"),
        );
        assert_eq!(s, DeviceState::Online);
        assert_eq!(d, "vm2/lxc2 (pve-manager/8.4.14)");
        // unreachable node → offline marker, not fabricated counts
        let (s, d) = pve_verdict(None, None, None);
        assert_eq!(s, DeviceState::Offline);
        assert_eq!(d, "unreachable");
        // unparseable counts render "?" and the summary cell drops out
        let (_, d) = pve_verdict(Some("pve-manager/8.4.14 (x)"), None, Some("2"));
        assert!(d.contains("vm?/lxc2"));
        assert_eq!(store::resources::parse_vm_counts(&d), None);
        // parse face behind vm:pve=2vm+2lxc
        assert_eq!(
            store::resources::parse_vm_counts("vm2/lxc2 (pve-manager/8.4.14)"),
            Some((2, 2))
        );
    }

    // ---- live faces (local box, unchanged behavior contracts) ----

    #[test]
    fn local_probe_finds_core_tools() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        let found = probe_tools(&c, "local").unwrap();
        // local dev box must have at least git+python3+rust toolchain
        assert!(
            found.len() >= 3,
            "expected >=3 tools, found {}",
            found.len()
        );
        let rows = store::resources::query(&c, Some(ResourceKind::Tool), Some("local")).unwrap();
        assert!(rows.iter().any(|r| r.name == "git"));
    }

    #[test]
    fn unreachable_host_records_offline() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        // a host alias that cannot exist — ssh fails fast with BatchMode
        probe_host_resources(&c, "nonexistent-host-xyz").unwrap();
        let rows =
            store::resources::query(&c, Some(ResourceKind::Host), Some("nonexistent-host-xyz"))
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "offline");
    }

    #[test]
    fn adb_absence_is_honest_zero() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        // local box may or may not have adb; either way this must not error
        let n = probe_adb_devices(&c, "local").unwrap();
        let _ = n; // 0 when no adb / no devices
    }

    #[test]
    fn parse_getprop_extracts_bracketed_properties() {
        let dump = "[ro.serialno]: [EMULATOR37X3X10X0]\n\
                    [ro.kernel.qemu]: [1]\n\
                    [ro.product.model]: [sdk_gphone64_x86_64]\n\
                    [ro.product.cpu.abilist]: [x86_64,arm64-v8a]\n\
                    garbage line\n";
        let props = parse_getprop(dump);
        let got = props_from_getprop(&props);
        assert_eq!(got.serialno.as_deref(), Some("EMULATOR37X3X10X0"));
        assert_eq!(got.qemu.as_deref(), Some("1"));
        assert_eq!(got.model.as_deref(), Some("sdk_gphone64_x86_64"));
        assert_eq!(got.abilist.as_deref(), Some("x86_64,arm64-v8a"));
        assert_eq!(got.vendor, None, "absent props stay None (honest absence)");
    }

    #[test]
    fn adb_bin_prefers_override_then_sdk_then_path() {
        // The env override wins for both local and remote hosts.
        std::env::set_var("FLEETD_ADB", "/opt/custom/adb");
        assert_eq!(adb_bin("local"), "/opt/custom/adb");
        assert_eq!(adb_bin("imac"), "/opt/custom/adb");
        std::env::remove_var("FLEETD_ADB");
        assert_eq!(adb_bin("imac"), "adb", "remote hosts keep their own PATH");
    }

    #[test]
    fn caps_column_is_idempotent_on_an_existing_db() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        // init is called on every CLI face — re-running must not fail.
        store::resources::init(&c).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM pragma_table_info('resources') WHERE name='caps'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "one and only one caps column");
    }

    // ---- probe deadline (PROBE-ADB-TIMEOUT) ----

    /// pids whose whole command line is exactly `argv` (regex
    /// metacharacters escaped, anchored): `pgrep -f` alone also hits any
    /// process that merely mentions the text.
    fn pgrep_exact(argv: &str) -> String {
        let escaped: String = argv
            .chars()
            .map(|c| {
                if ".^$*+?()[]{}|\\".contains(c) {
                    format!("\\{c}")
                } else {
                    c.to_string()
                }
            })
            .collect();
        let pattern = format!("^{}$", escaped);
        let out = Command::new("pgrep").args(["-f", &pattern]).output().unwrap();
        assert!(
            out.status.code() == Some(0) || out.status.code() == Some(1),
            "pgrep failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    // bash + pgrep + the process-group kill are unix semantics; on
    // windows the runner falls back to killing the child alone.
    #[cfg(unix)]
    #[test]
    fn deadline_kills_a_wedged_command_and_its_children() {
        // Two commands force bash to fork `sleep`: killing only the shell
        // would leave the grandchild alive (the hostexec lesson).
        let marker = "sleep 31.416";
        // Positive control: the detector sees a live marker process, so an
        // empty result below means "dead", not "pattern never matched".
        let mut control = Command::new("bash");
        control.arg("-c").arg(format!("{marker}; echo late"));
        control.process_group(0);
        let mut control = control.spawn().unwrap();
        let mut seen = String::new();
        for _ in 0..100 {
            seen = pgrep_exact(marker);
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!seen.is_empty(), "detector must see the live control");
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", control.id())])
            .status();
        let _ = control.kill();
        let _ = control.wait();
        assert!(pgrep_exact(marker).is_empty(), "control not cleaned up");

        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(format!("{marker}; echo late"));
        let started = Instant::now();
        let err = run_with_deadline(&mut cmd, Duration::from_millis(300)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(2), "returned after {took:?}");
        // The whole group died: the forked sleep is gone too.
        let left = pgrep_exact(marker);
        assert!(left.is_empty(), "orphan left behind: {left}");
    }

    // bash + pgrep + the process-group kill are unix semantics; on
    // windows the runner falls back to killing the child alone.
    #[cfg(unix)]
    #[test]
    fn deadline_runner_drains_large_output_without_deadlock() {
        // 300 KB on stdout and 200 KB on stderr, both far past the 64 KB
        // pipe buffer a plain wait-then-read would block on.
        let mut cmd = Command::new("bash");
        cmd.arg("-c").arg(
            "head -c 300000 /dev/zero | tr '\\0' x; head -c 200000 /dev/zero | tr '\\0' y >&2; echo tail",
        );
        let out = run_with_deadline(&mut cmd, Duration::from_secs(20)).unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stdout.len(), 300000 + 5, "300000 x's plus `tail\n`");
        assert!(stdout.starts_with(&"x".repeat(300000)));
        assert!(stdout.ends_with("tail\n"));
        assert_eq!(stderr.len(), 200000);
        assert!(stderr.chars().all(|c| c == 'y'));
    }

    #[test]
    fn probe_timeout_override_needs_a_positive_integer() {
        assert_eq!(timeout_from(None), PROBE_TIMEOUT);
        assert_eq!(timeout_from(Some("7")), Duration::from_secs(7));
        assert_eq!(timeout_from(Some(" 7 ")), Duration::from_secs(7));
        assert_eq!(timeout_from(Some("0")), PROBE_TIMEOUT, "zero is not a deadline");
        assert_eq!(timeout_from(Some("-3")), PROBE_TIMEOUT);
        assert_eq!(timeout_from(Some("soon")), PROBE_TIMEOUT);
        assert_eq!(timeout_from(Some("")), PROBE_TIMEOUT);
        assert_eq!(PROBE_TIMEOUT, Duration::from_secs(15));
    }

    // bash + pgrep + the process-group kill are unix semantics; on
    // windows the runner falls back to killing the child alone.
    #[cfg(unix)]
    #[test]
    fn wedged_adb_getprop_costs_the_deadline_not_the_sweep() {
        // A fake adb: `devices -l` reports one online device, `shell
        // getprop` wedges like an emulator with a dead adbd. Nothing here
        // touches FLEETD_ADB or the timeout env.
        let dir = std::env::temp_dir().join(format!("fleetd-probe-fake-adb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let adb = dir.join("adb");
        std::fs::write(
            &adb,
            "#!/bin/sh\n             case \"$1\" in\n               devices) printf 'List of devices attached\\nemulator-5554\\tdevice product:p model:m device:emu64xa transport_id:1\\n' ;;\n               -s) exec sleep 31.417 ;;\n             esac\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Positive control for the detector: the fake adb's getprop path
        // does put a `sleep 31.417` on the box.
        let mut control = Command::new(adb.to_str().unwrap());
        control.args(["-s", "emulator-5554", "shell", "getprop"]);
        control.process_group(0);
        let mut control = control.spawn().unwrap();
        let mut seen = String::new();
        for _ in 0..100 {
            seen = pgrep_exact("sleep 31.417");
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!seen.is_empty(), "fake adb must wedge into the marked sleep");
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", control.id())])
            .status();
        let _ = control.kill();
        let _ = control.wait();

        let c = rusqlite::Connection::open_in_memory().unwrap();
        store::resources::init(&c).unwrap();
        let started = Instant::now();
        let n = probe_adb_devices_with(&c, "local", adb.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        let took = started.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(n, 1, "the device is still recorded");
        assert!(took < Duration::from_secs(10), "returned after {took:?}");
        let (detail, state): (String, String) = c
            .query_row(
                "SELECT detail, state FROM resources WHERE kind='device' AND host='local' AND name='emulator-5554'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(detail, "android (device, getprop failed)");
        assert_eq!(state, "online");
        let left = pgrep_exact("sleep 31.417");
        assert!(left.is_empty(), "getprop left sleeping: {left}");
    }

    // ---- script deadline (PROBE-SCRIPT-DEADLINE) ----

    #[test]
    fn script_timeout_parsing_keeps_the_wide_cap() {
        assert_eq!(SCRIPT_TIMEOUT, Duration::from_secs(120));
        assert_eq!(timeout_from_secs(Some("7"), SCRIPT_TIMEOUT), Duration::from_secs(7));
        assert_eq!(timeout_from_secs(Some(" 7 "), SCRIPT_TIMEOUT), Duration::from_secs(7));
        assert_eq!(timeout_from_secs(Some("0"), SCRIPT_TIMEOUT), SCRIPT_TIMEOUT, "zero is not a deadline");
        assert_eq!(timeout_from_secs(Some("-3"), SCRIPT_TIMEOUT), SCRIPT_TIMEOUT);
        assert_eq!(timeout_from_secs(Some("soon"), SCRIPT_TIMEOUT), SCRIPT_TIMEOUT);
        assert_eq!(timeout_from_secs(Some(""), SCRIPT_TIMEOUT), SCRIPT_TIMEOUT);
        assert_eq!(timeout_from_secs(None, SCRIPT_TIMEOUT), SCRIPT_TIMEOUT);
        // The one-line probe default routes through the same parser and
        // stays at 15 s.
        assert_eq!(timeout_from(Some("7")), Duration::from_secs(7));
        assert_eq!(timeout_from(None), PROBE_TIMEOUT);
    }

    #[cfg(unix)]
    #[test]
    fn script_face_returns_stdout_under_the_cap() {
        assert_eq!(
            run_bash_script_with("local", "echo ok", Duration::from_secs(5)).as_deref(),
            Some("ok")
        );
        // Empty output still reads as "not probed"; a failing local script
        // keeps its old shape (stdout is what counts, not the exit code).
        assert_eq!(run_bash_script_with("local", "true", Duration::from_secs(5)), None);
        assert_eq!(
            run_bash_script_with("local", "exit 3; echo x", Duration::from_secs(5)).as_deref(),
            None,
            "nothing after exit: empty stdout"
        );
        assert_eq!(
            run_bash_script_with("local", "echo x; exit 3", Duration::from_secs(5)).as_deref(),
            Some("x")
        );
        // The production entry: the default cap, same result.
        assert_eq!(run_bash_script("local", "printf 'a\\nb\\n'").as_deref(), Some("a\nb"));
    }

    // bash + pgrep + the process-group kill are unix semantics; on
    // windows the runner falls back to killing the child alone.
    #[cfg(unix)]
    #[test]
    fn wedged_script_costs_the_deadline_not_the_sweep() {
        let marker = "sleep 31.418";
        // Positive control for the detector (see
        // deadline_kills_a_wedged_command_and_its_children).
        let mut control = Command::new("bash");
        control.arg("-c").arg(format!("{marker}; echo late"));
        control.process_group(0);
        let mut control = control.spawn().unwrap();
        let mut seen = String::new();
        for _ in 0..100 {
            seen = pgrep_exact(marker);
            if !seen.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!seen.is_empty(), "detector must see the live control");
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", control.id())])
            .status();
        let _ = control.kill();
        let _ = control.wait();
        assert!(pgrep_exact(marker).is_empty(), "control not cleaned up");

        let started = Instant::now();
        let out = run_bash_script_with("local", &format!("{marker}; echo late"), Duration::from_secs(1));
        let took = started.elapsed();
        assert_eq!(out, None, "a killed script reads as not probed");
        assert!(took < Duration::from_secs(5), "returned after {took:?}");
        // The whole group died: the forked sleep is gone too.
        let left = pgrep_exact(marker);
        assert!(left.is_empty(), "orphan left behind: {left}");
    }
}
