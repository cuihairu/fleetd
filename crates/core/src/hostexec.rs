//! hostexec: the `fleetd host` remote-execution face (FLEETD-HOSTRUN-001).
//!
//! One native command surface for driving registered hosts — replaces the
//! hand-rolled scp+ssh+ps1 chains agents previously improvised per task.
//! Every operation rides the same Host config the dispatcher uses
//! (Host{name, ssh, os, workdir}), with:
//! - output cleaning: ANSI/OSC escape strip, CR normalize, BOM/UTF-16
//!   decode ("encoding dirty" from Windows PowerShell), blank-line trim;
//! - a hard per-command timeout (default 60s): the local child is killed —
//!   for ssh faces the remote session dies with the connection;
//! - exit-code verification: failures return the raw output (never silent).
//!
//! Pure std — no new dependencies. Windows remote faces reuse the RES-002
//! probe conventions: scp lands the file home-relative, execution is
//! `powershell -NoProfile -ExecutionPolicy Bypass -File <name>`.

use crate::config::{FleetConfig, Host};
use anyhow::{anyhow, bail, Context, Result};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Per-command timeout when the caller does not pass one.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Per-stream cap on what the local face keeps in memory (`run_dur*`). A
/// child may write without end (`cat /dev/zero`); past the cap the pump
/// keeps draining so the pipe never blocks, but drops the bytes and flags
/// the cut. 64 MiB is ~6x the largest payload the exec face was asked to
/// carry end to end (IROH-006); larger transfers belong to `host get`.
pub const OUTPUT_CAP_BYTES: usize = 64 << 20;

/// One finished (or timed-out) execution.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// Process exit code; None when killed by timeout or the child never
    /// reported one.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// Cleaned stdout — safe to paste into a conversation.
    pub stdout: String,
    /// Cleaned stderr.
    pub stderr: String,
    /// The child's exact stdout bytes, before any decoding (IROH-006: the
    /// exec face ships these; the text fields are a presentation of them).
    pub stdout_raw: Vec<u8>,
    /// The child's exact stderr bytes.
    pub stderr_raw: Vec<u8>,
    /// True when stdout exceeded [`OUTPUT_CAP_BYTES`] and was cut.
    pub stdout_cut: bool,
    /// True when stderr exceeded [`OUTPUT_CAP_BYTES`] and was cut.
    pub stderr_cut: bool,
    pub duration_ms: u128,
}

impl RunOutcome {
    pub fn ok(&self) -> bool {
        !self.timed_out && self.exit_code == Some(0)
    }

    /// An outcome from the child's exact bytes; the text fields are derived
    /// the same way the local face derives them.
    pub fn from_raw(exit_code: Option<i32>, stdout_raw: Vec<u8>, stderr_raw: Vec<u8>) -> Self {
        let stdout = clean_text(&decode_output(&stdout_raw));
        let stderr = clean_text(&decode_output(&stderr_raw));
        Self {
            exit_code,
            timed_out: false,
            stdout,
            stderr,
            stdout_raw,
            stderr_raw,
            stdout_cut: false,
            stderr_cut: false,
            duration_ms: 0,
        }
    }
}

/// Look up a registered host by name (the `hosts` config section).
pub fn resolve(cfg: &FleetConfig, name: &str) -> Result<Host> {
    cfg.hosts
        .iter()
        .find(|h| h.name == name)
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "unknown host {:?} (registered: {})",
                name,
                cfg.hosts
                    .iter()
                    .map(|h| h.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

// ---------------------------------------------------------------------------
// output cleaning
// ---------------------------------------------------------------------------

/// Decode raw child output to text: handles UTF-8 with/without BOM and the
/// UTF-16LE that Windows PowerShell sometimes emits over ssh ("encoding
/// dirty" from the hand-rolled era) — with the BOM, or bare (PowerShell's
/// `>>` append leaves UTF-16LE units with no BOM once anything else was
/// appended to the same file; the classic "E N V = C : \" rendering).
/// Undecodable bytes become U+FFFD.
pub fn decode_output(raw: &[u8]) -> String {
    // UTF-16LE BOM (0xFF 0xFE) — PowerShell 5.1 redirect noise.
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
        return decode_utf16le(&raw[2..]);
    }
    // Bare UTF-16LE heuristic: mostly-ASCII text shows ~50% NUL bytes at
    // odd offsets. ASCII console output never does.
    if raw.len() >= 8 && raw.len() % 2 == 0 {
        let odd_nul = raw.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        let high = raw.iter().filter(|&&b| b >= 0x80).count();
        if odd_nul * 4 > raw.len() / 2 && high * 4 < raw.len() {
            return decode_utf16le(raw);
        }
    }
    // UTF-8 BOM or plain UTF-8 / ASCII — lossy is right for console output.
    String::from_utf8_lossy(raw).into_owned()
}

fn decode_utf16le(raw: &[u8]) -> String {
    let units: Vec<u16> = raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Strip terminal control noise from one decoded stream:
/// - ANSI CSI sequences (colors, cursor moves): ESC [ ... final byte
/// - OSC sequences (window title, hyperlinks): ESC ] ... BEL or ESC \
/// - remaining 2-char ESC pairs (charset shifts like `ESC ( B`)
/// - CR: CRLF collapses to LF; lone CR (progress redraws) drops
/// - leading/trailing blank lines trim
pub fn clean_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                // CSI: consume to the final byte 0x40..=0x7E.
                while let Some(f) = chars.next() {
                    if ('\u{40}'..='\u{7e}').contains(&f) {
                        break;
                    }
                }
            }
            Some(']') => {
                // OSC: consume to BEL or ST (ESC \).
                while let Some(f) = chars.next() {
                    if f == '\u{7}' {
                        break;
                    }
                    if f == '\u{1b}' {
                        chars.next(); // swallow the ST's '\'
                        break;
                    }
                }
            }
            Some(_) => {} // 2-char escape: already consumed both
            None => {}
        }
    }
    // CR normalize: "\r\n" -> "\n"; lone "\r" (redraw cursor returns) drops.
    let mut norm = String::with_capacity(out.len());
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                continue; // the \n itself is kept on the next iteration
            }
            continue; // lone CR
        }
        if matches!(c, '\u{0a0d}' | '\u{0a00}' | '\u{0d00}' | '\u{0d0a}') {
            // CR/LF byte pairs misread as one UTF-16 unit (mixed-encoding
            // appends). Gurmukhi/Malayalam letters never occur in real
            // console output — every unit built from 0A/0D bytes is a
            // line ending.
            norm.push('\n');
            continue;
        }
        norm.push(c);
    }
    // Trim blank lines at both ends; keep interior structure intact.
    let trimmed = norm
        .lines()
        .skip_while(|l| l.trim().is_empty())
        .collect::<Vec<_>>();
    let end = trimmed
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map(|p| p + 1)
        .unwrap_or(0);
    trimmed[..end].join("\n")
}

// ---------------------------------------------------------------------------
// execution core
// ---------------------------------------------------------------------------

/// Build the ssh/scp argument prefix shared by every remote face.
/// LogLevel=ERROR suppresses client-side chatter (post-quantum warnings,
/// MOTD) that would otherwise pollute the cleaned output.
fn ssh_base(host: &Host) -> Vec<String> {
    let mut base = vec![
        "-o".into(),
        "ConnectTimeout=8".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "LogLevel=ERROR".into(),
    ];
    // Jump-host routing (D-13, 2026-11-29 user order): `ssh -J bastion target`
    // when the host declares a jump — used when the direct ZT/LAN path flaps
    // but the bastion has a stable LAN path to the target (e.g. work-runner
    // via cuihaitao at 0ms).
    if !host.jump.is_empty() {
        base.push("-J".into());
        base.push(host.jump.clone());
    }
    base.push(host.ssh.clone());
    base
}

/// Run `cmd` on `host` (ssh for remote, direct process for ssh=="local").
/// `capture` selects piped output; callers that only want the exit use it
/// to keep large outputs out of memory.
pub fn run(host: &Host, cmd: &str, timeout_secs: u64) -> Result<RunOutcome> {
    run_dur(host, cmd, Duration::from_secs(timeout_secs))
}

/// The local machine as a [`Host`]: what the iroh exec face executes on
/// (IROH-002). Same shape as the `hosts` entry named "local".
pub fn local_host() -> Host {
    Host {
        name: "local".into(),
        ssh: "local".into(),
        max_concurrent: 1,
        os: std::env::consts::OS.into(),
        workdir: String::new(),
        scratch: String::new(),
        cleanup_hours: 0,
        jump: String::new(),
        iroh_id: None,
        repo: Vec::new(),
    }
}

/// Like [`run`] with a millisecond-precise deadline (IROH-002 exec
/// requests carry `timeout_ms`; whole-second rounding would turn a 300 ms
/// request into a 1 s one).
pub fn run_dur(host: &Host, cmd: &str, timeout: Duration) -> Result<RunOutcome> {
    run_dur_in(host, cmd, timeout, None)
}

/// Like [`run_dur`] with an explicit working directory for the local face
/// (`ssh == "local"` only; an ssh host lands in its own home regardless).
/// A missing directory fails the spawn with the OS error — callers report
/// it, they do not fall back to some other directory.
pub fn run_dur_in(
    host: &Host,
    cmd: &str,
    timeout: Duration,
    cwd: Option<&str>,
) -> Result<RunOutcome> {
    let started = Instant::now();
    let mut command = if host.ssh == "local" {
        // Shell -c so quoting works exactly like the remote face.
        let (shell, flag): (&str, &str) = if cfg!(target_os = "windows") {
            ("cmd", "/c")
        } else {
            ("sh", "-c")
        };
        let mut c = Command::new(shell);
        c.arg(flag).arg(cmd);
        c
    } else if host.os == "windows" {
        // chcp 65001: remote cmd builtins emit OEM codepage (GBK on zh
        // Windows) — the "mojibake" of the hand-rolled era. UTF-8 codepage
        // applies to this connection only and decodes cleanly.
        // cmd /c wrapper (2026-11-29): hosts whose default shell is
        // PowerShell (openclaw) reject cmd syntax (`&&` → AmpersandNotAllowed);
        // forcing cmd makes the command surface identical across windows hosts.
        let mut c = Command::new("ssh");
        c.args(ssh_base(host));
        c.arg(format!("cmd /c \"chcp 65001>nul & {cmd}\""));
        c
    } else {
        let mut c = Command::new("ssh");
        c.args(ssh_base(host));
        c.arg(cmd);
        c
    };
    if let (Some(dir), "local") = (cwd, host.ssh.as_str()) {
        command.current_dir(dir);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group so a TTY Ctrl-C on the fleetd side never leaves the
    // child orphaned mid-write; also lets the timeout kill be unambiguous.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("spawn {} -> {:?}", host.name, cmd))?;

    // Drain pipes while polling (FLEETD-OPLOG-001 fix): a child writing
    // more than the ~64KB pipe buffer blocks forever if nobody reads until
    // exit — try_wait never sees it finish and the timeout kills healthy
    // work (2000-line tails, verbose builds). Pump threads read to EOF
    // concurrently; EOF arrives the moment the child exits (or is killed).
    // Each pump keeps at most `cap` bytes and reports whether it dropped
    // the rest (IROH-006): an endless writer must not grow the serve
    // process without bound, and a cut must be visible, never silent.
    fn drain<R: std::io::Read + Send + 'static>(
        pipe: Option<R>,
        cap: usize,
    ) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
        std::thread::spawn(move || match pipe {
            None => (Vec::new(), false),
            Some(mut r) => read_capped(&mut r, cap),
        })
    }
    let so_t = drain(child.stdout.take(), OUTPUT_CAP_BYTES);
    let se_t = drain(child.stderr.take(), OUTPUT_CAP_BYTES);

    // Poll for exit; the pumps keep the pipes clear meanwhile. The poll
    // backs off from 1 ms to 40 ms so a fast command reports its real
    // elapsed time (a flat 40 ms step made every `hostname` look like 40).
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let mut step_ms = 1u64;
    loop {
        match child.try_wait()? {
            Some(status) => {
                let _ = child.wait(); // reap; pipes already at EOF
                let (so_buf, so_cut) = so_t.join().unwrap_or_default();
                let (se_buf, se_cut) = se_t.join().unwrap_or_default();
                let mut out = RunOutcome::from_raw(status.code(), so_buf, se_buf);
                out.stdout_cut = so_cut;
                out.stderr_cut = se_cut;
                out.duration_ms = started.elapsed().as_millis();
                return Ok(out);
            }
            None => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(step_ms));
                step_ms = (step_ms * 2).min(40);
            }
        }
    }
    // Timeout: kill the whole process group, not just the child. `sh -c`
    // forks its command (dash does), so killing the shell alone leaves the
    // grandchild alive holding the pipe write ends — the pumps see no EOF
    // and the join below blocks until the orphan finishes on its own
    // (`sleep 5` at a 300 ms deadline reported 5006 ms, IROH-002). With our
    // own group a negative pid reaches every descendant; the remote session
    // of an ssh host is torn down by sshd on connection loss. Killing
    // closes the pipes, so the pumps unblock; join them so no thread
    // outlives the call.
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
    let _ = so_t.join();
    let _ = se_t.join();
    Ok(RunOutcome {
        exit_code: None,
        timed_out: true,
        stdout: String::new(),
        stderr: format!("TIMEOUT after {}ms: {}", timeout.as_millis(), cmd),
        stdout_raw: Vec::new(),
        stderr_raw: Vec::new(),
        stdout_cut: false,
        stderr_cut: false,
        duration_ms: started.elapsed().as_millis(),
    })
}

/// Read up to `cap` bytes, then keep reading and discarding until EOF so
/// the writer never blocks on a full pipe. Returns what was kept and
/// whether anything was dropped.
fn read_capped<R: std::io::Read>(r: &mut R, cap: usize) -> (Vec<u8>, bool) {
    use std::io::Read;
    let mut kept = Vec::new();
    let mut limited = (&mut *r).take(cap as u64);
    let _ = limited.read_to_end(&mut kept);
    drop(limited);
    let mut cut = false;
    let mut sink = [0u8; 64 * 1024];
    loop {
        match r.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => cut = true,
            Err(_) => break,
        }
    }
    (kept, cut)
}

/// Run and enforce the verification face: non-zero exit / timeout is an
/// Err carrying the raw streams (never silently swallowed).
pub fn run_checked(host: &Host, cmd: &str, timeout_secs: u64) -> Result<RunOutcome> {
    let out = run(host, cmd, timeout_secs)?;
    if out.timed_out {
        bail!("TIMEOUT on {}: {} ({}ms)", host.name, cmd, out.duration_ms);
    }
    if out.exit_code != Some(0) {
        bail!(
            "exit {} on {}: {}\nstdout:\n{}\nstderr:\n{}",
            out.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".into()),
            host.name,
            cmd,
            out.stdout,
            out.stderr
        );
    }
    Ok(out)
}

/// Tiny stable hash for remote temp filenames (no uuid dep).
pub fn hash8(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (h & 0xffff_ffff) as u32)
}

/// Run with automatic reconnect retries (D-14, 2026-11-29 user order:
/// reconnect at once when a link drops): flapping ZT/LAN links get an
/// immediate 3-attempt retry ladder (2s/5s/15s backoff) so a short link
/// outage no longer fails
/// the operation. Only connection-class failures retry — a command that
/// genuinely ran and exited non-zero is returned as-is.
pub fn run_with_retry(host: &Host, cmd: &str, timeout_secs: u64) -> Result<RunOutcome> {
    let mut last: Option<anyhow::Error> = None;
    for (attempt, delay) in [0u64, 2, 5, 15].into_iter().enumerate() {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(delay));
        }
        match run_checked(host, cmd, timeout_secs) {
            Ok(out) => return Ok(out),
            Err(e) => {
                let msg = format!("{e:#}");
                let conn_failure = msg.contains("timed out")
                    || msg.contains("TIMEOUT")
                    || msg.contains("No route")
                    || msg.contains("Connection refused")
                    || msg.contains("Connection closed")
                    || msg.contains("unreachable");
                if !conn_failure {
                    return Err(e);
                }
                eprintln!(
                    "host retry {}/3 on {} (link flap): {}",
                    attempt + 1,
                    host.name,
                    msg.lines().next().unwrap_or("")
                );
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("retry exhausted")))
}

// ---------------------------------------------------------------------------
// file transfer (put/get) — scp wrappers with path conventions
// ---------------------------------------------------------------------------

/// Push a local file. Default remote path: the host's workdir (or home) +
/// the local basename.
pub fn put(host: &Host, local: &std::path::Path, remote: Option<&str>) -> Result<String> {
    let fname = local
        .file_name()
        .context("put: local path has no file name")?
        .to_string_lossy()
        .to_string();
    let remote = match remote {
        Some(r) => r.to_string(),
        None => {
            let base = if host.workdir.is_empty() {
                String::new()
            } else if host.os == "windows" {
                format!("{}\\", host.workdir.trim_end_matches(['/', '\\']))
            } else {
                format!("{}/", host.workdir.trim_end_matches('/'))
            };
            format!("{base}{fname}")
        }
    };
    if host.ssh == "local" {
        let dst = shellexpand_home(&remote)?;
        std::fs::copy(local, &dst).with_context(|| format!("put local -> {}", dst.display()))?;
        return Ok(dst.display().to_string());
    }
    let mut c = Command::new("scp");
    c.args([
        "-o",
        "ConnectTimeout=8",
        "-o",
        "BatchMode=yes",
        "-o",
        "LogLevel=ERROR",
    ]);
    c.arg(local).arg(format!("{}:{}", host.ssh, remote));
    let out = c.output().context("spawn scp (put)")?;
    if !out.status.success() {
        bail!(
            "put failed (scp exit {:?}): {}\n{}",
            out.status.code(),
            clean_text(&decode_output(&out.stdout)),
            clean_text(&decode_output(&out.stderr))
        );
    }
    Ok(remote)
}

/// Pull a remote file. Default local path: ./<basename>.
pub fn get(host: &Host, remote: &str, local: Option<&std::path::Path>) -> Result<PathBufLocal> {
    let basename = remote.rsplit(['/', '\\']).next().unwrap_or(remote);
    let local = match local {
        Some(l) => l.to_path_buf(),
        None => std::path::PathBuf::from(basename),
    };
    if host.ssh == "local" {
        let src = shellexpand_home(remote)?;
        std::fs::copy(&src, &local).with_context(|| format!("get local {}", src.display()))?;
        return Ok(PathBufLocal(local));
    }
    let mut c = Command::new("scp");
    c.args([
        "-o",
        "ConnectTimeout=8",
        "-o",
        "BatchMode=yes",
        "-o",
        "LogLevel=ERROR",
    ]);
    c.arg(format!("{}:{}", host.ssh, remote)).arg(&local);
    let out = c.output().context("spawn scp (get)")?;
    if !out.status.success() {
        bail!(
            "get failed (scp exit {:?}): {}\n{}",
            out.status.code(),
            clean_text(&decode_output(&out.stdout)),
            clean_text(&decode_output(&out.stderr))
        );
    }
    Ok(PathBufLocal(local))
}

/// Newtype so `get` can return a real path without glob-importing PathBuf
/// into every caller.
pub struct PathBufLocal(pub std::path::PathBuf);

/// Expand a leading `~` against the local home (local face paths only).
fn shellexpand_home(p: &str) -> Result<std::path::PathBuf> {
    if let Some(rest) = p.strip_prefix("~/") {
        let home = dirs::home_dir().context("home dir")?;
        return Ok(home.join(rest));
    }
    Ok(std::path::PathBuf::from(p))
}

// ---------------------------------------------------------------------------
// ps1 face (R2): push -> execute -> cleanup
// ---------------------------------------------------------------------------

/// Execute a local .ps1 on a Windows host: push under a hashed name
/// (home-relative, the RES-002 convention), run with -NoProfile, then
/// delete. `$ProgressPreference` is silenced on the pushed copy — progress
/// rendering was half the "dirty output" of the hand-rolled era. The
/// script body is NOT otherwise modified.
pub fn ps1(host: &Host, local_script: &std::path::Path, timeout_secs: u64) -> Result<RunOutcome> {
    if host.os != "windows" {
        bail!(
            "ps1 face targets windows hosts ({} is {})",
            host.name,
            host.os
        );
    }
    let body = std::fs::read_to_string(local_script)
        .with_context(|| format!("read script {}", local_script.display()))?;
    let wrapped = format!(
        "$ProgressPreference = 'SilentlyContinue'\r\n$ErrorActionPreference = 'Continue'\r\n{body}"
    );
    let tmp = std::env::temp_dir().join(format!("fleetd-ps1-{}.ps1", hash8(&body)));
    std::fs::write(&tmp, wrapped)?;
    let remote_name = format!("fleetd-{}.ps1", hash8(&body));
    let pushed = put(host, &tmp, Some(&remote_name))?;
    let _ = std::fs::remove_file(&tmp);
    let run_cmd = format!("powershell -NoProfile -ExecutionPolicy Bypass -File {pushed}");
    let outcome = run(host, &run_cmd, timeout_secs)?;
    // Cleanup regardless of the script's own fate; failure here is
    // best-effort (next push overwrites by hash anyway).
    let _ = run(host, &format!("cmd /c del /q {pushed}"), 15);
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// screenshot face (R3)
// ---------------------------------------------------------------------------

/// The ps1 body for the Windows screenshot: CopyFromScreen of the full
/// virtual screen into %USERPROFILE%\fleetd-shot.png. Runs through the
/// schtasks interactive channel — a screenshot taken inside an ssh session
/// lands on the non-interactive desktop and comes back black (known).
pub const SHOT_PS1: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$b = [System.Windows.Forms.SystemInformation]::VirtualScreen
$bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($b.X, $b.Y, 0, 0, $bmp.Size)
$bmp.Save("$env:USERPROFILE\fleetd-shot.png", [System.Drawing.Imaging.ImageFormat]::Png)
"#;

/// schtasks arguments for the interactive one-shot task (pure — unit-tested).
/// /SC ONCE /ST are mandatory syntax for /Create; /IT = interactive: runs
/// in the logged-on user's desktop session, which is exactly what the ssh
/// session cannot reach. `/TR` points at a single-token .bat wrapper —
/// Windows OpenSSH strips inner quotes before cmd, so multi-token /TR
/// values (powershell + args) get torn apart and never parse.
pub fn schtask_create_args(runner_bat: &str) -> Vec<String> {
    vec![
        "/Create".into(),
        "/F".into(),
        "/SC".into(),
        "ONCE".into(),
        "/ST".into(),
        "00:00".into(),
        "/TN".into(),
        "fleetd-shot".into(),
        "/TR".into(),
        runner_bat.to_string(),
        "/IT".into(),
    ]
}

/// Capture a screenshot into `local_out`. Windows goes through the
/// schtasks interactive channel (create -> run -> poll for the png ->
/// scp back -> cleanup); macOS uses `screencapture -x`, Linux tries
/// gnome-spectrum/scrot/import in order.
pub fn shot(host: &Host, local_out: &std::path::Path, timeout_secs: u64) -> Result<()> {
    match host.os.as_str() {
        "windows" => {
            // Push the capture script + a single-token .bat runner (quote
            // stripping through ssh->cmd makes multi-token /TR unusable).
            let tag = hash8(&host.name);
            let tmp = std::env::temp_dir().join(format!("fleetd-shot-{tag}.ps1"));
            std::fs::write(&tmp, SHOT_PS1)?;
            let remote_script = format!("fleetd-shot-{tag}.ps1");
            put(host, &tmp, Some(&remote_script))?;
            let _ = std::fs::remove_file(&tmp);
            let remote_bat = format!("fleetd-shot-{tag}.bat");
            let bat_tmp = std::env::temp_dir().join(format!("fleetd-shot-{tag}.bat"));
            // %USERPROFILE% absolute path INSIDE the bat: schtasks tasks
            // start in system32, so a relative -File never resolves. Quotes
            // are safe here — the bat is parsed by cmd directly, no ssh in
            // between.
            std::fs::write(
                &bat_tmp,
                format!(
                    "@powershell -NoProfile -ExecutionPolicy Bypass -File \"%USERPROFILE%\\{remote_script}\"\r\n"
                ),
            )?;
            put(host, &bat_tmp, Some(&remote_bat))?;
            let _ = std::fs::remove_file(&bat_tmp);

            // Interactive scheduled task, then trigger it.
            let create = run_checked(
                host,
                &format!("schtasks {}", schtask_create_args(&remote_bat).join(" ")),
                20,
            );
            if let Err(e) = create {
                let _ = run(host, "schtasks /Delete /F /TN fleetd-shot", 10);
                bail!("schtasks create failed: {e}");
            }
            let _ = run_checked(host, "schtasks /Run /TN fleetd-shot", 15);

            // Poll for the png (the task runs on the user's desktop, takes
            // a moment to start PowerShell + capture).
            let png_remote = "fleetd-shot.png";
            let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(20));
            let mut landed = false;
            while Instant::now() < deadline {
                let probe = run(
                    host,
                    "powershell -NoProfile -Command \"Test-Path $env:USERPROFILE\\fleetd-shot.png\"",
                    15,
                )?;
                if probe.ok() && probe.stdout.trim().eq_ignore_ascii_case("true") {
                    landed = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(600));
            }
            // Cleanup regardless; then transfer if we got a shot.
            let _ = run(host, "schtasks /Delete /F /TN fleetd-shot", 10);
            let _ = run(
                host,
                &format!("cmd /c del /q {remote_script} {remote_bat}"),
                10,
            );
            if !landed {
                bail!(
                    "screenshot never landed on {} (interactive session idle?)",
                    host.name
                );
            }
            let g = get(host, png_remote, Some(local_out))?;
            let _ = run(host, "cmd /c del /q fleetd-shot.png", 10);
            let _ = g;
            Ok(())
        }
        "macos" => {
            let remote_png = "/tmp/fleetd-shot.png";
            run_checked(
                host,
                &format!("screencapture -x {remote_png}"),
                timeout_secs,
            )?;
            let _ = get(host, remote_png, Some(local_out))?;
            let _ = run(host, &format!("rm -f {remote_png}"), 10);
            Ok(())
        }
        _ => {
            // Linux: whatever the desktop provides.
            let remote_png = "/tmp/fleetd-shot.png";
            run(
                host,
                &format!(
                    "gnome-screenshot -f {remote_png} 2>/dev/null || scrot -o {remote_png} 2>/dev/null || import -window root {remote_png}"
                ),
                timeout_secs,
            )?;
            let _ = get(host, remote_png, Some(local_out))?;
            let _ = run(host, &format!("rm -f {remote_png}"), 10);
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// log tail (R5)
// ---------------------------------------------------------------------------

/// Last `n` lines of a remote log, cleaned. Windows reads via PowerShell
/// (handles live UTF-8 logs); Unix uses tail.
pub fn log_tail(host: &Host, path: &str, n: usize) -> Result<String> {
    let cmd = if host.os == "windows" {
        // -LiteralPath: paths with [..] are data dirs for Godot apps
        // ("[unnamed project]"), and -Path treats brackets as wildcards.
        format!(
            "powershell -NoProfile -Command \"Get-Content -LiteralPath '{path}' -Tail {n} -ErrorAction Stop\""
        )
    } else {
        format!("tail -n {n} {path}")
    };
    let out = run_checked(host, &cmd, DEFAULT_TIMEOUT_SECS)?;
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_host() -> Host {
        Host {
            name: "local".into(),
            ssh: "local".into(),
            max_concurrent: 1,
            os: "linux".into(),
            workdir: String::new(),
            scratch: String::new(),
            cleanup_hours: 0,
            jump: String::new(),
            iroh_id: None,
            repo: Vec::new(),
        }
    }

    #[test]
    fn run_drains_output_larger_than_pipe_buffer() {
        // Regression (FLEETD-OPLOG-001): ~128KB of output once deadlocked
        // the poll loop — nobody read the pipes until exit, so the child
        // blocked on a full pipe buffer and the timeout killed healthy
        // work. The pump threads must let it finish.
        let out = run(&local_host(), "head -c 131072 /dev/zero | tr '\\0' 'x'", 30).expect("run");
        assert!(!out.timed_out, "large output must not hit the timeout");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout.len(), 131072);
    }

    #[cfg(unix)]
    #[test]
    fn deadline_kills_the_forked_grandchild_too() {
        // Regression (IROH-002): `sh -c` forks its command, so killing the
        // shell alone left `sleep` alive holding the pipes — the pumps saw
        // no EOF and a 300 ms deadline took the full 5 s to return.
        let out = run_dur(&local_host(), "sleep 5", Duration::from_millis(300)).expect("run");
        assert!(out.timed_out);
        assert!(
            (300..1_000).contains(&out.duration_ms),
            "elapsed {} ms, want the 300 ms deadline plus the kill, not the 5 s",
            out.duration_ms
        );
        assert!(out.stderr.contains("TIMEOUT after 300ms"));
    }

    #[test]
    fn run_dur_in_honors_workdir_for_local() {
        let tmp = std::env::temp_dir();
        let out = run_dur_in(
            &local_host(),
            "pwd",
            Duration::from_secs(10),
            Some(tmp.to_str().unwrap()),
        )
        .expect("run");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, tmp.display().to_string());
        // No directory given: the caller's cwd, as before.
        let out = run_dur_in(&local_host(), "pwd", Duration::from_secs(10), None).expect("run");
        assert_eq!(
            out.stdout,
            std::env::current_dir().unwrap().display().to_string()
        );
    }

    #[test]
    fn clean_strips_ansi_colors_and_cursor() {
        let s = "\u{1b}[32mgreen\u{1b}[0m \u{1b}[2K\u{1b}[1;1Hplain\u{1b}[?25l";
        assert_eq!(clean_text(s), "green plain");
    }

    #[test]
    fn clean_strips_osc_title_and_hyperlink() {
        let s = "\u{1b}]0;window title\u{7}body\u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\";
        assert_eq!(clean_text(s), "bodylink");
    }

    #[test]
    fn clean_normalizes_cr_and_trims_blank_lines() {
        let s = "\r\n\r\nline1\r\nline2\r\r\n\r\n";
        assert_eq!(clean_text(s), "line1\nline2");
    }

    #[test]
    fn clean_keeps_interior_structure() {
        let s = "a\n\n  \nb";
        assert_eq!(clean_text(s), "a\n\n  \nb");
    }

    #[test]
    fn decode_handles_utf16le_bom() {
        let mut raw = vec![0xFF, 0xFE];
        for u in "hi there".encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_output(&raw), "hi there");
    }

    #[test]
    fn decode_detects_bare_utf16le_appends() {
        // PowerShell `>>` output with no BOM: every other byte NUL.
        let mut raw: Vec<u8> = Vec::new();
        for u in "ENV=C:\\Users\\cui".encode_utf16() {
            raw.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_output(&raw), "ENV=C:\\Users\\cui");
        // Plain ASCII must NOT trigger the heuristic.
        assert_eq!(decode_output(b"plain ascii text"), "plain ascii text");
    }

    #[test]
    fn decode_passes_utf8_and_bom() {
        assert_eq!(decode_output("\u{feff}ok".as_bytes()), "\u{feff}ok");
        assert_eq!(decode_output(b"plain"), "plain");
        // Invalid UTF-8 without a UTF-16 BOM -> lossy U+FFFD.
        assert_eq!(decode_output(b"\xfa\xfa broken"), "\u{fffd}\u{fffd} broken");
    }

    #[test]
    fn resolve_reports_registered_hosts() {
        let cfg: FleetConfig = toml::from_str(
            r#"
[[hosts]]
name = "imac"
ssh = "imac"
os = "windows"
[[hosts]]
name = "local"
ssh = "local"
"#,
        )
        .unwrap();
        assert_eq!(resolve(&cfg, "imac").unwrap().os, "windows");
        let e = resolve(&cfg, "nope").unwrap_err().to_string();
        assert!(e.contains("imac, local"), "error lists registered: {e}");
    }

    #[test]
    fn hash8_is_stable_and_short() {
        assert_eq!(hash8("abc"), hash8("abc"));
        assert_ne!(hash8("abc"), hash8("abd"));
        assert_eq!(hash8("abc").len(), 8);
    }

    #[test]
    fn schtask_args_use_single_token_runner() {
        let a = schtask_create_args("fleetd-shot-x.bat");
        assert!(a.contains(&"/IT".to_string()), "interactive channel");
        assert!(
            a.windows(2).any(|w| w[0] == "/SC" && w[1] == "ONCE"),
            "mandatory /SC ONCE"
        );
        let tr_pos = a.iter().position(|s| s == "fleetd-shot-x.bat").unwrap();
        assert_eq!(a[tr_pos - 1], "/TR");
        // Single token: no spaces/quotes to be stripped by ssh->cmd.
        assert!(
            !a[tr_pos].contains([' ', '"']),
            "runner is one token: {}",
            a[tr_pos]
        );
    }

    #[test]
    fn shot_ps1_saves_png_to_profile() {
        assert!(SHOT_PS1.contains("fleetd-shot.png"));
        assert!(SHOT_PS1.contains("CopyFromScreen"));
    }

    #[test]
    fn run_outcome_ok_gate() {
        let mut o = RunOutcome::from_raw(Some(0), Vec::new(), Vec::new());
        o.duration_ms = 1;
        assert!(o.ok());
        o.exit_code = Some(1);
        assert!(!o.ok());
        o.exit_code = None;
        o.timed_out = true;
        assert!(!o.ok());
    }

    #[test]
    fn read_capped_keeps_the_head_and_drains_the_rest() {
        let data: Vec<u8> = (0..=255u8).cycle().take(40_000).collect();
        let (kept, cut) = read_capped(&mut &data[..], 10_000);
        assert_eq!(kept, data[..10_000]);
        assert!(cut);
        // Exactly the cap and then EOF is not a cut.
        let (kept, cut) = read_capped(&mut &data[..10_000], 10_000);
        assert_eq!(kept.len(), 10_000);
        assert!(!cut);
        let (kept, cut) = read_capped(&mut &data[..3], 10_000);
        assert_eq!(kept, data[..3]);
        assert!(!cut);
    }

    #[test]
    fn from_raw_keeps_the_exact_bytes_beside_the_text() {
        // NULs, a lone 0x80, CR and an ANSI sequence: the text view is
        // cleaned, the raw view is the child's bytes (IROH-006).
        let raw = b"ok\r\n\x1b[31mred\x1b[0m \x80\x00";
        let o = RunOutcome::from_raw(Some(0), raw.to_vec(), Vec::new());
        assert_eq!(o.stdout_raw, raw.to_vec());
        assert_eq!(o.stdout, "ok\nred \u{fffd}\u{0}");
        assert!(!o.stdout_cut && !o.stderr_cut);
        assert!(o.stdout_raw.iter().any(|&b| b == 0x1b));
    }

    #[test]
    fn run_dur_in_keeps_non_utf8_output_as_bytes() {
        let out = run_dur(
            &local_host(),
            // octal escapes: dash's printf has no \x
            "printf 'a\\377\\376\\000b'",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(out.stdout_raw, b"a\xff\xfe\x00b");
        // A small run is never cut.
        assert!(!out.stdout_cut && !out.stderr_cut);
    }
}
