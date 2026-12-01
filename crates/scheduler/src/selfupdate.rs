//! Self-update face (FLEETD-SELF-001): bring the fleet's binaries up to
//! origin/main, one machine shape at a time, with a rollback path.
//!
//! Version identity is the git short hash baked in at build time
//! (`FLEETD_BUILD_HASH`, see the root build.rs). `--check` only reads;
//! the default flow per host shape is:
//! - local: fresh binary is already in target/release after a build, so an
//!   update means rebuild + restart the systemd unit (the unit points at the
//!   build output directly).
//! - remote linux (work-runner shape): scp the binary to a `.new` temp name,
//!   then a remote one-liner keeps a `.bak` and atomically renames — the
//!   window where the binary is missing is one rename syscall.
//! - windows (imac shape): same scp-to-temp trick, then a PowerShell script
//!   stops the service, swaps the exe, starts it again — stop window is the
//!   script's own runtime, kept well under the 10 s acceptance bar.
//!
//! Safety rails: an update refuses to bounce a serve with live work unless
//! `--restart` was given, every replacement keeps exactly one `.bak`, and
//! `update_applied` / `update_rollback` land in the events table.

use anyhow::{bail, Context, Result};
use std::process::Command;

/// Build-time git short hash (root build.rs). The version identity.
pub const BUILD_HASH: &str = env!("FLEETD_BUILD_HASH");

/// The `fleetd --version` string: workspace version + git hash suffix.
pub fn version_string() -> String {
    format!("fleetd {}+g{BUILD_HASH}", env!("CARGO_PKG_VERSION"))
}

/// What an update actually swapped, read off the binaries on the target —
/// never the CLI's own build hash: the binary that runs `update` is usually
/// already the new one (rebuilt before the swap), so it says nothing about
/// what was in service (observed live 2026-12-01: `ec2010e -> ec2010e`
/// printed while `.bak` was `2e08d18`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swap {
    /// The commit this update shipped: HEAD after the pull (`local`), the
    /// scp'd CLI binary's hash (linux ships), or main's tip (the windows
    /// artifact is built by CI and its commit is not readable from here).
    pub pushed: String,
    /// The binary file the swap replaced, on the target: `.bak --version`.
    pub remote_before: String,
    /// The binary now in place on the target: `fleetd --version` there.
    pub remote_after: String,
}

impl Swap {
    /// One line for the CLI, the ledger note and the auto-tick report.
    pub fn line(&self) -> String {
        format!(
            "pushed {}, remote {} -> {}",
            self.pushed, self.remote_before, self.remote_after
        )
    }
}

/// The short hash out of a `fleetd 0.1.0+g<hash>` line; `?` when absent.
pub(crate) fn hash_after_plus_g(version: &str) -> String {
    version
        .trim()
        .rsplit_once("+g")
        .and_then(|(_, h)| h.split_whitespace().next())
        .unwrap_or("?")
        .to_string()
}

/// The `bak <version>` / `new <version>` lines a swap script prints.
pub(crate) fn swap_versions(out: &str) -> (String, String) {
    let mut bak = "?".to_string();
    let mut new = "?".to_string();
    for line in out.lines() {
        let (key, rest) = line.trim().split_once(' ').unwrap_or(("", ""));
        match key {
            "bak" => bak = hash_after_plus_g(rest),
            "new" => new = hash_after_plus_g(rest),
            _ => {}
        }
    }
    (bak, new)
}

/// `<bin> --version` on this machine, first line; `?` when it cannot run.
/// The probe runs with a cleared environment and an empty HOME: a `.bak` may
/// be an older build, and an old CLI must never touch the real fleetd home
/// (seat KB: probing an old binary needs env_clear + empty HOME).
fn version_of(bin: &std::path::Path) -> String {
    Command::new(bin)
        .arg("--version")
        .env_clear()
        .env("HOME", "")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_string())
        .map(|v| hash_after_plus_g(&v))
        .unwrap_or_else(|| "?".to_string())
}

/// Remote hosts the update face knows, in default update order. Mirrors the
/// infra-watch machine list (same three ships). The `[update] hosts` list
/// in fleet.toml overrides it (SELFUPDATE-001b).
pub const UPDATE_HOSTS: &[&str] = &["local", "work-runner", "imac"];

/// The ships `update --all` walks: the config's `[update] hosts` when it
/// has any, the built-in list otherwise (also without a config at all).
pub fn update_hosts(cfg: Option<&fleetd_core::config::FleetConfig>) -> Vec<String> {
    match cfg.map(|c| c.update.hosts.as_slice()) {
        Some(hs) if !hs.is_empty() => hs.to_vec(),
        _ => UPDATE_HOSTS.iter().map(|s| s.to_string()).collect(),
    }
}

/// Which swap path a host takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Local,
    Linux,
    Windows,
}

/// `local` is always this box; a configured host with `os = "windows"`
/// takes the CI-artifact path, and so does the legacy name `imac` when the
/// config says nothing about it; every other host is a linux ship.
pub fn shape_for(host: &str, cfg: Option<&fleetd_core::config::FleetConfig>) -> Shape {
    if host == "local" {
        return Shape::Local;
    }
    let configured = cfg.and_then(|c| c.hosts.iter().find(|h| h.name == host));
    match configured.map(|h| h.os.as_str()) {
        Some("windows") => Shape::Windows,
        Some(_) => Shape::Linux,
        None if host == "imac" => Shape::Windows,
        None => Shape::Linux,
    }
}

/// One host's update on its shape's path. The swap logic lives in the three
/// `update_*` functions; this is only the routing the CLI used to inline.
pub fn run_update(host: &str, shape: Shape, restart: bool) -> Result<Swap> {
    match shape {
        Shape::Local => update_local(restart),
        Shape::Windows => update_remote_windows(host, restart),
        Shape::Linux => update_remote_linux(host, restart),
    }
}

/// Absolute path of this build's binary — the source every remote copy reads.
pub fn built_binary() -> std::path::PathBuf {
    // target/<profile>/fleetd relative to the manifest dir at runtime is not
    // knowable portably; use current_exe, which for CLI runs IS this binary.
    on_disk_path(std::env::current_exe().unwrap_or_else(|_| "fleetd".into()))
}

/// `/proc/self/exe` answers "<path> (deleted)" once the file behind the
/// running image has been replaced — which is exactly what `update --all`
/// does between the local rebuild and the linux ships (first live run: scp
/// was handed `.../fleetd (deleted)` and the ship failed). The path on disk
/// is the freshly built binary the ships are meant to receive.
pub fn on_disk_path(exe: std::path::PathBuf) -> std::path::PathBuf {
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(live) => std::path::PathBuf::from(live),
        None => exe,
    }
}

/// Read origin/main's tip. Explicit network failure — `--check` must say so
/// rather than half-update.
pub fn origin_head() -> Result<String> {
    let out = Command::new("git")
        .args(["ls-remote", "origin", "refs/heads/main"])
        .output()
        .context("git ls-remote failed (is git installed?)")?;
    if !out.status.success() {
        bail!(
            "cannot reach origin: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let line = String::from_utf8_lossy(&out.stdout);
    let head: String = line.split_whitespace().next().unwrap_or("").to_string();
    if head.len() < 7 {
        bail!("origin/main not found in ls-remote output");
    }
    Ok(head.chars().take(7).collect())
}

/// First 7 hex chars of a full sha — the short form the build hash uses.
/// Anything that is not a sha (empty output, an error body) reads as "?".
pub(crate) fn short_sha(sha: &str) -> String {
    let s: String = sha.trim().chars().take(7).collect();
    if s.len() == 7 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        s
    } else {
        "?".into()
    }
}

/// Commit of the newest unexpired `fleetd-windows-msvc` artifact — the exe
/// `gh run download --name` is about to hand us — via the artifacts API
/// (`gh run download` itself does not say which commit it picked). Falls
/// back to origin/main's tip, the historical label, when gh is not
/// authenticated or answers something unexpected.
pub fn artifact_head_sha() -> String {
    let out = Command::new("gh")
        .args([
            "api",
            "repos/cuihairu/fleetd/actions/artifacts?name=fleetd-windows-msvc&per_page=20",
            "--jq",
            "[.artifacts[]|select(.expired==false)]|sort_by(.created_at)|last|.workflow_run.head_sha",
        ])
        .output();
    let sha = out
        .ok()
        .filter(|o| o.status.success())
        .map(|o| short_sha(&String::from_utf8_lossy(&o.stdout)));
    match sha {
        Some(s) if s != "?" => s,
        _ => origin_head().unwrap_or_else(|_| "?".into()),
    }
}

/// What `--check` reports. `up_to_date` compares the build hash, not the
/// working tree — a dirty tree is irrelevant to binary identity.
#[derive(Debug)]
pub struct UpdateCheck {
    pub origin_main: String,
    pub build_hash: String,
    pub up_to_date: bool,
    pub behind_by: Option<String>,
}

/// Run the read-only check. `behind_by` lists the commits origin has that we
/// lack (best effort; absent when git log fails offline-rebuild trees).
pub fn check() -> Result<UpdateCheck> {
    let origin_main = origin_head()?;
    let up_to_date = origin_main.starts_with(BUILD_HASH);
    let behind_by = if up_to_date {
        None
    } else {
        Command::new("git")
            .args(["rev-list", &format!("{BUILD_HASH}..origin/main")])
            .output()
            .ok()
            .map(|o| {
                let n = String::from_utf8_lossy(&o.stdout).lines().count();
                format!("{n} commits")
            })
    };
    Ok(UpdateCheck {
        origin_main,
        build_hash: BUILD_HASH.to_string(),
        up_to_date,
        behind_by,
    })
}

/// One autonomous self-update tick (FLEETD-SELFBUILD-001, T2): the serve
/// runs this every 6 hours. Up to date -> report; origin moved -> wait for
/// an idle fleet (live work is never interrupted, the tick defers), then
/// pull + rebuild + restart. Any failure rolls the local binary back so a
/// broken build on origin can never brick the flagship.
pub fn auto_tick() -> String {
    match auto_tick_inner() {
        Ok(line) => line,
        Err(e) => match rollback("local", false) {
            Ok(()) => format!("update failed, rolled back: {e:#}"),
            Err(rb) => format!("update failed AND rollback failed: {e:#} | {rb:#}"),
        },
    }
}

fn auto_tick_inner() -> Result<String> {
    let c = check()?;
    if c.up_to_date {
        return Ok(format!("up to date ({})", c.build_hash));
    }
    if let Some((running, queued)) = live_load() {
        if running + queued > 0 {
            return Ok(format!(
                "behind {} but busy, deferred ({} running, {} queued)",
                c.origin_main, running, queued
            ));
        }
    }
    let swap = update_local(true)?;
    Ok(format!("updated {}", swap.line()))
}

/// The total running+queued load across the live machine pool, via the
/// flagship's /v1/machines face. None when the face is unreachable (CLI run
/// without a serve) — the caller decides whether that blocks.
pub fn live_load() -> Option<(u64, u64)> {
    let machines = crate::events::fetch_machines_via_socket()?;
    let running: u64 = machines.iter().map(|m| m.running as u64).sum();
    let queued: u64 = machines.iter().map(|m| m.queued as u64).sum();
    Some((running, queued))
}

/// Refuse to bounce a serve that still has live work, unless --restart.
pub fn guard_live_work(restart: bool) -> Result<()> {
    match live_load() {
        Some((r, q)) if r + q > 0 && !restart => {
            bail!("serve has live work (running={r} queued={q}); pass --restart to bounce anyway")
        }
        _ => Ok(()),
    }
}

/// One sh() helper for the module: run, return trimmed stdout, fail loudly
/// with stderr on nonzero exit.
fn sh(cmd: &str) -> Result<String> {
    let out = Command::new("bash")
        .arg("-c")
        .arg(cmd)
        .output()
        .with_context(|| format!("spawn: {cmd}"))?;
    if !out.status.success() {
        bail!(
            "`{cmd}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Record an update lifecycle event into the ledger (best effort — an event
/// write failure must not fail the update itself).
fn note(kind: &str, note: &str) {
    if let Ok(c) = store::ledger::open() {
        let _ = store::ledger::record_event(&c, "local", kind, None, Some(note));
    }
}

/// Local update: the systemd unit points at target/release, so "replace" is
/// a rebuild plus a unit restart. The `.bak` keeps the pre-update binary for
/// `update --rollback`. The swap is read off the files, not off this CLI's
/// build hash (see `Swap`).
pub fn update_local(restart: bool) -> Result<Swap> {
    let active = built_binary();
    let bak = active.with_extension("bak");
    if active.exists() {
        std::fs::copy(&active, &bak)
            .with_context(|| format!("backup {} -> {}", active.display(), bak.display()))?;
    }
    sh("git -C /home/cui/workspaces/fleetd pull --ff-only")
        .context("git pull failed; local tree left untouched")?;
    sh("cargo build --release --manifest-path /home/cui/workspaces/fleetd/Cargo.toml")
        .context("release build failed; old binary still in place")?;
    let swap = Swap {
        pushed: sh("git -C /home/cui/workspaces/fleetd rev-parse --short HEAD")?,
        remote_before: version_of(&bak),
        remote_after: version_of(&active),
    };
    if restart {
        sh("systemctl --user restart fleetd").context("restart fleetd unit")?;
    }
    note(
        "update_applied",
        &format!("local {} restart={restart}", swap.line()),
    );
    Ok(swap)
}

/// The libpython shared library this binary dynamically links (pyhost
/// embeds CPython), from ldd; None when statically linked or absent. Ships
/// without the system python package would otherwise die on exec with
/// `libpython3.14.so.1.0: cannot open shared object file` (observed live on
/// work-runner, 2026-11-28 — the update must ship the library alongside).
pub fn bundled_libpython() -> Option<String> {
    let out = Command::new("ldd").arg(built_binary()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if line.contains("libpython") && line.contains("=>") {
            let path = line.split("=>").nth(1)?.trim();
            let path = path.split_whitespace().next()?;
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

/// The system stdlib tree to bundle (/usr/lib/python3.x on Debian-shaped
/// hosts), found by probing the known roots. None when this host has no
/// system python — then the bundle has no stdlib and remote pyhost stays
/// dependent on whatever the ship already has.
pub fn system_stdlib_dir() -> Option<String> {
    for base in ["/usr/lib", "/usr/local/lib"] {
        if let Ok(entries) = std::fs::read_dir(base) {
            let mut found: Vec<(String, String)> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.starts_with("python3."))
                .map(|n| {
                    let p = format!("{base}/{n}");
                    // Sort key: the numeric minor, newest wins.
                    let minor: u32 = n.trim_start_matches("python3.").parse().unwrap_or(0);
                    (p, minor.to_string())
                })
                .collect();
            found.sort_by(|a, b| b.1.cmp(&a.1));
            if let Some((p, _)) = found.first() {
                return Some(p.clone());
            }
        }
    }
    None
}

/// The `--restart` tail of a remote update/rollback script. Two shapes of
/// remote ship: with a `fleetd.service` user unit (work-runner) the unit
/// owns serve — restart it, and never pkill + relaunch by hand, because the
/// unit auto-restarts whatever was killed and the hand-launched process
/// becomes a SECOND serve on the same ledger and socket (observed live,
/// IROH-002). Without a unit the relaunch is detached: the SSH session must
/// not own the process, hence setsid + nohup + redirect (same
/// LD_LIBRARY_PATH injection, or the new exec dies where the version probe
/// did). The serve log lands in the fleetd home (truncated per launch): the
/// iroh face prints its bound sockets there, and a bare process has no
/// journald unit to read them from. Ends in `pgrep` so a dead serve fails
/// the ssh round.
fn remote_restart_script(dir: &str, ld: &str) -> String {
    let port = fleetd_core::config::DEFAULT_PORT;
    format!(
        "if systemctl --user cat fleetd.service >/dev/null 2>&1; then \
             systemctl --user restart fleetd.service; sleep 2; \
         else \
             pkill -x fleetd || true; sleep 1; \
             {ld} setsid nohup {dir}/fleetd serve --port {port} --http >$HOME/{dir}/serve.log 2>&1 & \
             sleep 1; \
         fi; pgrep -x fleetd"
    )
}

/// Remote linux update: scp to an absolute `.new` path (sftp does not expand
/// `$HOME` in target paths), ship the libpython dependency alongside, then
/// one `set -e` ssh round keeps `.bak` and renames — a failing step aborts
/// the whole chain and the ssh exit code carries the failure (a bare `;`
/// chain once masked a rc=127 and left the ship half-updated, observed live).
/// `--restart` restarts the `fleetd.service` user unit when the ship has one
/// (work-runner does), else bounces the bare `fleetd serve` process
/// (observed: `/home/<user>/.fleetd/fleetd serve --port 3790`).
/// The `.bak` version probe of a remote swap script: `?` when the backup
/// cannot run (too old, missing its runtime) so `set -e` never aborts the
/// chain after a swap that already succeeded. The env assignment sits BEFORE
/// `timeout` — `timeout 10 LD_LIBRARY_PATH=... x` execs the assignment as
/// the program name and exits 127 (observed live on work-runner 2026-12-01:
/// `remote ? -> bb41d79` with a perfectly runnable `.bak`).
fn bak_probe(dir: &str, ld: &str) -> String {
    format!("{ld} timeout 10 {dir}/fleetd.bak --version || echo ?")
}

/// The swap part of a remote linux update script (runs under `set -e`).
/// After the rename it prints the two versions the swap produced, `bak` and
/// `new`, for `swap_versions` to parse. The new binary's probe stays a real
/// step (a binary that cannot even print its version fails the round, as
/// before).
fn remote_swap_script(dir: &str, ld: &str) -> String {
    format!(
        "set -e; \
         cp {dir}/fleetd {dir}/fleetd.bak; \
         mv {dir}/fleetd.new {dir}/fleetd; \
         chmod +x {dir}/fleetd; \
         new=$({ld} {dir}/fleetd --version); \
         echo \"bak $({})\"; \
         echo \"new $new\"",
        bak_probe(dir, ld)
    )
}

pub fn update_remote_linux(host: &str, restart: bool) -> Result<Swap> {
    let active = built_binary();
    // Home-relative paths: sftp resolves them against the login dir and an
    // absolute `host:/home/...` target once exited 0 without landing the
    // file (observed live on work-runner, 2026-11-28) — relative works.
    let dir = ".fleetd";
    sh(&format!(
        "ssh -o BatchMode=yes {host} 'mkdir -p {dir}/runtime/lib'"
    ))?;
    // Bundle the runtime the way the exe expects it (pyhost looks for
    // runtime/lib/python3.x next to the binary): the shared library plus
    // the stdlib tree. Ships without the system python package would
    // otherwise die on `No module named 'encodings'` (observed live on
    // work-runner AND imac, 2026-11-28).
    if let Some(lib) = bundled_libpython() {
        // Explicit remote filename — a trailing-slash directory target
        // exits 0 without landing the file under sftp (observed live).
        let name = lib.rsplit('/').next().unwrap_or("libpython3.so");
        sh(&format!(
            "scp -o BatchMode=yes {lib} {host}:{dir}/runtime/lib/{name}"
        ))
        .with_context(|| format!("scp {lib} to {host}"))?;
    }
    // The stdlib tree rides a tar stream — scp has no -r equivalent that
    // survives the sftp path quirks, and tar preserves everything in one shot.
    if let Some(stdlib) = system_stdlib_dir() {
        sh(&format!(
            "tar -C {stdlib} -cf - . | ssh -o BatchMode=yes {host} \
             'mkdir -p {dir}/runtime/lib/python3.14 && tar -C {dir}/runtime/lib/python3.14 -xf -'"
        ))
        .with_context(|| format!("ship stdlib tree to {host}"))?;
    }
    sh(&format!(
        "scp -o BatchMode=yes {} {host}:{dir}/fleetd.new",
        active.display()
    ))
    .with_context(|| format!("scp binary to {host}"))?;
    // LD_LIBRARY_PATH uses $HOME on purpose: the whole script sits inside a
    // single-quoted ssh command, so the REMOTE shell expands it.
    let ld = "LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib";
    let mut script = remote_swap_script(dir, ld);
    if restart {
        script.push_str(&format!("; {}", remote_restart_script(dir, ld)));
    }
    let version_out = sh(&format!("ssh -o BatchMode=yes {host} '{script}'"))
        .with_context(|| format!("remote swap on {host}"))?;
    let (remote_before, remote_after) = swap_versions(&version_out);
    let swap = Swap {
        // The file that was just shipped, read off the file — not this
        // CLI's build hash, which `update --all` has usually just replaced
        // with a newer build on the local step.
        pushed: version_of(&active),
        remote_before,
        remote_after,
    };
    note(
        "update_applied",
        &format!("{host} {} restart={restart}", swap.line()),
    );
    Ok(swap)
}

/// The windows swap script (PowerShell 5.1): stop-service → backup → swap →
/// start-service, stop window measured in-script, then the two versions the
/// swap produced as `bak`/`new` lines for `swap_versions`. The version
/// probes only exec `fleetd.exe --version` (the version face returns before
/// any config); `tray.exe` has no version face and is never probed.
fn windows_swap_script() -> String {
    // Swap via Copy-Item -Force, NOT Move-Item: Windows PowerShell 5.1
    // refuses to Move over an existing file ("cannot rename because the file
    // already exists", observed live 2026-11-28 — the service bounced but
    // the old exe stayed). Overwrite-copy then drop the temp file.
    // After Stop-Service, drain-wait up to 8 s for the exe to unlock: a
    // stray serve started outside the service (observed live: PID from the
    // previous day) keeps fleetd.exe locked and Stop-Service never touches
    // it — bounded wait, then a hard kill so the swap always proceeds.
    // The version probes run through Start-Process (CreateProcess), never
    // the call operator: `& fleetd.exe.bak` is refused by PowerShell — a
    // path whose extension is not in PATHEXT is a "document", not a program
    // (observed live 2026-12-01: every windows read-back said `bak ?`).
    // Each probe waits at most 10 s and kills a hung binary.
    format!(
        "$ErrorActionPreference='Stop'; \
         $d='C:/Users/cui/.fleetd'; \
         $t = Measure-Command {{ \
             Stop-Service FleetD -Force; \
             $deadline = (Get-Date).AddSeconds(8); \
             while ((Get-Date) -lt $deadline -and \
                    (Get-Process fleetd -ErrorAction SilentlyContinue)) {{ \
                 Start-Sleep -Milliseconds 200 }}; \
             if (Get-Process fleetd -ErrorAction SilentlyContinue) {{ \
                 Stop-Process -Name fleetd -Force -ErrorAction SilentlyContinue }}; \
             Copy-Item \"$d/fleetd.exe\" \"$d/fleetd.exe.bak\" -Force; \
             Copy-Item \"$d/fleetd.new.exe\" \"$d/fleetd.exe\" -Force; \
             Remove-Item \"$d/fleetd.new.exe\" -Force; \
             if (Test-Path \"$d/fleetd-tray.exe.new\") {{ \
                 Copy-Item \"$d/fleetd-tray.exe\" \"$d/fleetd-tray.exe.bak\" -Force -ErrorAction SilentlyContinue; \
                 Copy-Item \"$d/fleetd-tray.exe.new\" \"$d/fleetd-tray.exe\" -Force; \
                 Remove-Item \"$d/fleetd-tray.exe.new\" -Force }}; \
             Start-Service FleetD }}; \
         Write-Output ('stop_window_ms=' + [int]$t.TotalMilliseconds); \
         (Get-Service FleetD).Status; \
         $tmp = [System.IO.Path]::GetTempFileName(); \
         try {{ \
             $p = Start-Process -FilePath \"$d/fleetd.exe.bak\" -ArgumentList '--version' -NoNewWindow -PassThru -RedirectStandardOutput $tmp -ErrorAction Stop; \
             if (-not $p.WaitForExit(10000)) {{ $p.Kill(); throw 'bak probe timed out' }}; \
             Write-Output ('bak ' + ((Get-Content $tmp -Raw) -replace '\\s+$', '')) \
         }} catch {{ Write-Output 'bak ?' }}; \
         try {{ \
             $p = Start-Process -FilePath \"$d/fleetd.exe\" -ArgumentList '--version' -NoNewWindow -PassThru -RedirectStandardOutput $tmp -ErrorAction Stop; \
             if (-not $p.WaitForExit(10000)) {{ $p.Kill(); throw 'new probe timed out' }}; \
             Write-Output ('new ' + ((Get-Content $tmp -Raw) -replace '\\s+$', '')) \
         }} catch {{ Write-Output 'new ?' }}; \
         Remove-Item $tmp -Force -ErrorAction SilentlyContinue"
    )
}

/// Windows update: the msvc exe cannot be produced on this linux control
/// box, so it comes from CI — the newest `fleetd-windows-msvc` artifact
/// (see .github/workflows/windows.yml). One PowerShell script then does
/// stop-service → backup → swap → start-service (plus tray replacement when
/// the artifact carries it), with the stop window measured in-script.
/// `pushed` is the commit of that artifact (`artifact_head_sha`); origin's
/// tip is only the fallback when the API does not answer — the artifact can
/// lag origin while CI is still running.
pub fn update_remote_windows(host: &str, restart: bool) -> Result<Swap> {
    let _ = restart; // the service bounce IS the restart; guard ran upstream
    let tmp = std::env::temp_dir().join("fleetd-imac-update");
    sh(&format!(
        "rm -rf {} && mkdir -p {} && gh run download -R cuihairu/fleetd \
         --name fleetd-windows-msvc -D {} && ls {}/fleetd.exe",
        tmp.display(),
        tmp.display(),
        tmp.display(),
        tmp.display()
    ))
    .context(
        "no fleetd-windows-msvc artifact available (the windows CI on main \
         must be green first); nothing was touched",
    )?;
    sh(&format!(
        "scp -o BatchMode=yes {}/fleetd.exe {host}:C:/Users/cui/.fleetd/fleetd.new.exe",
        tmp.display()
    ))
    .with_context(|| format!("scp binary to {host}"))?;
    // Tray rides along when the artifact carries it — best effort.
    let _ = sh(&format!(
        "scp -o BatchMode=yes {}/tray.exe {host}:C:/Users/cui/.fleetd/fleetd-tray.exe.new",
        tmp.display()
    ));
    let ps = windows_swap_script();
    // The script rides a FILE, not the command line: a quoted one-liner
    // inside `bash -c "ssh ... powershell -Command '...'"` gets its $vars
    // expanded by the LOCAL bash (observed live 2026-11-28: $d/$t arrived
    // empty and PowerShell died on a parse error before touching the
    // service). scp the script, then run it via the `&` call operator —
    // the `-File` form once dropped every argument on this ship and just
    // printed the interactive banner. With ErrorActionPreference=Stop any
    // failing step aborts with a nonzero exit, so sh() surfaces it.
    let ps_path = std::env::temp_dir().join("fleetd-imac-update.ps1");
    std::fs::write(&ps_path, &ps).context("write update script")?;
    sh(&format!(
        "scp -o BatchMode=yes {} {host}:C:/Users/cui/.fleetd/update.ps1",
        ps_path.display()
    ))
    .with_context(|| format!("scp update script to {host}"))?;
    let out = sh(&format!(
        "ssh -o BatchMode=yes {host} \
         \"powershell -NoProfile -Command \\\"& 'C:/Users/cui/.fleetd/update.ps1'\\\"\""
    ))
    .with_context(|| format!("windows swap on {host}"))?;
    println!("{out}"); // stop_window_ms=... + service status + bak/new — the evidence
    let (remote_before, remote_after) = swap_versions(&out);
    let swap = Swap {
        pushed: artifact_head_sha(),
        remote_before,
        remote_after,
    };
    note(
        "update_applied",
        &format!("{host} {} restart=true", swap.line()),
    );
    Ok(swap)
}

/// Rollback: restore the `.bak` over the active binary on the given host
/// ("local" for this machine) and bounce the face so it takes effect.
pub fn rollback(host: &str, restart: bool) -> Result<()> {
    match host {
        "local" => {
            let active = built_binary();
            let bak = active.with_extension("bak");
            if !bak.exists() {
                bail!("no {} — nothing to roll back to", bak.display());
            }
            // Rename, not copy: the running serve executes this exact file,
            // and Linux refuses to write a busy executable (Text file busy).
            let staged = active.with_extension("bak.rollback");
            std::fs::copy(&bak, &staged).context("stage backup for rollback")?;
            std::fs::rename(&staged, &active).context("restore backup over active binary")?;
            if restart {
                sh("systemctl --user restart fleetd").context("restart fleetd unit")?;
            }
        }
        _ => {
            let dir = ".fleetd";
            let ld = "LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib";
            let mut script =
                format!("set -e; cp {dir}/fleetd.bak {dir}/fleetd; {ld} {dir}/fleetd --version");
            if restart {
                script.push_str(&format!("; {}", remote_restart_script(dir, ld)));
            }
            sh(&format!("ssh -o BatchMode=yes {host} '{script}'"))
                .with_context(|| format!("rollback on {host}"))?;
        }
    }
    note("update_rollback", &format!("{host} restart={restart}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_restart_prefers_the_unit_and_never_fails_on_pkill() {
        let script = remote_restart_script(".fleetd", "LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib");
        // Unit first: a pkill+relaunch next to a unit yields a second serve.
        assert!(script.starts_with("if systemctl --user cat fleetd.service"));
        assert!(script.contains("systemctl --user restart fleetd.service"));
        assert!(script.contains("pkill -x fleetd || true"), "set -e must not abort on nothing to kill");
        assert!(script.contains(&format!(
            "setsid nohup .fleetd/fleetd serve --port {} --http",
            fleetd_core::config::DEFAULT_PORT
        )));
        assert!(script.contains("LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib setsid"));
        assert!(script.contains(">$HOME/.fleetd/serve.log"), "bare ships keep the serve log");
        assert!(script.trim_end().ends_with("fi; pgrep -x fleetd"), "a dead serve fails the round");
    }

    #[test]
    fn version_string_carries_hash_suffix() {
        let v = version_string();
        // Release-gate rule (2026-11-29 user order): fleetd has no published
        // release yet — dev builds are always 0.1.0+g<hash> until the user
        // cuts a real release. Never bump the workspace version preemptively.
        assert!(v.starts_with("fleetd 0.1.0+g"), "got: {v}");
        // The hash part is 7 hex chars when the build tree was a git repo.
        let hash = v.rsplit("+g").next().unwrap();
        assert!(hash.len() == 7 || hash == "unknown", "got: {hash}");
    }

    #[test]
    fn update_hosts_cover_the_fleet() {
        assert_eq!(UPDATE_HOSTS, &["local", "work-runner", "imac"]);
    }

    #[test]
    fn short_sha_keeps_seven_hex_chars_and_reads_anything_else_as_unknown() {
        assert_eq!(short_sha("108aca870f40bfdf6062927ba57d2abc14c8e8b4\n"), "108aca8");
        assert_eq!(short_sha("936e921"), "936e921");
        assert_eq!(short_sha(""), "?");
        assert_eq!(short_sha("not a sha"), "?");
        assert_eq!(short_sha("108ac"), "?", "too short is not a short sha");
    }

    #[test]
    fn on_disk_path_drops_the_deleted_marker_of_a_replaced_image() {
        use std::path::PathBuf;
        assert_eq!(
            on_disk_path(PathBuf::from(
                "/home/cui/workspaces/fleetd/target/release/fleetd (deleted)"
            )),
            PathBuf::from("/home/cui/workspaces/fleetd/target/release/fleetd")
        );
        // A live image, and a directory that merely ends like the marker, are
        // left alone.
        assert_eq!(on_disk_path(PathBuf::from("/usr/bin/fleetd")), PathBuf::from("/usr/bin/fleetd"));
        assert_eq!(on_disk_path(PathBuf::from("/x/(deleted)")), PathBuf::from("/x/(deleted)"));
        // Whatever /proc says about this very test binary, never the marker.
        let exe = std::env::current_exe().unwrap();
        assert!(!on_disk_path(exe).to_string_lossy().ends_with(" (deleted)"));
    }

    #[test]
    fn update_hosts_prefer_the_config_and_fall_back_to_the_builtin_list() {
        use fleetd_core::config::FleetConfig;
        // No fleet.toml (or an unparsable one): the built-in ships, in order.
        assert_eq!(update_hosts(None), ["local", "work-runner", "imac"]);
        // A `[update] hosts` list replaces it wholesale.
        let cfg: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"dev\"\nssh=\"dev\"\nos=\"windows\"\n\n[update]\nhosts=[\"local\", \"dev\"]\n",
        )
        .unwrap();
        assert_eq!(update_hosts(Some(&cfg)), ["local", "dev"]);
        // An empty list is not "update nothing": it falls back too.
        let empty: FleetConfig =
            toml::from_str("[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n\n[update]\nhosts=[]\n").unwrap();
        assert!(empty.update.hosts.is_empty());
        assert_eq!(update_hosts(Some(&empty)), ["local", "work-runner", "imac"]);
    }

    #[test]
    fn shape_follows_the_config_os_and_keeps_the_legacy_imac_name() {
        use fleetd_core::config::FleetConfig;
        let cfg: FleetConfig = toml::from_str(
            "[[hosts]]\nname=\"dev\"\nssh=\"dev\"\nos=\"windows\"\n[[hosts]]\nname=\"wr\"\nssh=\"wr\"\n",
        )
        .unwrap();
        // `local` is always this box, config or not.
        assert_eq!(shape_for("local", Some(&cfg)), Shape::Local);
        assert_eq!(shape_for("local", None), Shape::Local);
        // A configured host is routed by its `os` row.
        assert_eq!(shape_for("dev", Some(&cfg)), Shape::Windows);
        assert_eq!(shape_for("wr", Some(&cfg)), Shape::Linux);
        // The legacy name stays windows when the config says nothing about
        // it — the historical hardcoded match, kept as data.
        assert_eq!(shape_for("imac", Some(&cfg)), Shape::Windows);
        assert_eq!(shape_for("imac", None), Shape::Windows);
        // Any other unconfigured name is a linux ship.
        assert_eq!(shape_for("wr", None), Shape::Linux);
    }

    #[test]
    fn guard_allows_idle_or_absent_face() {
        // Whatever the live face says, an explicit --restart always passes.
        assert!(guard_live_work(true).is_ok());
    }

    #[test]
    fn hash_after_plus_g_reads_the_short_hash() {
        assert_eq!(hash_after_plus_g("fleetd 0.1.0+g56782de"), "56782de");
        assert_eq!(
            hash_after_plus_g("fleetd 0.1.0+g56782de\nsecond line"),
            "56782de"
        );
        // No +g suffix (a release build, an empty probe) reads as unknown.
        assert_eq!(hash_after_plus_g("fleetd 0.1.0"), "?");
        assert_eq!(hash_after_plus_g(""), "?");
    }

    #[test]
    fn swap_versions_reads_the_linux_swap_output() {
        // What the work-runner round prints: bak/new lines, then the pgrep
        // tail of the restart script.
        let out = "bak fleetd 0.1.0+g2e08d18\nnew fleetd 0.1.0+g56782de\n12345\n";
        assert_eq!(
            swap_versions(out),
            ("2e08d18".to_string(), "56782de".to_string())
        );
    }

    #[test]
    fn swap_versions_keeps_unknown_when_a_probe_did_not_answer() {
        assert_eq!(
            swap_versions("stop_window_ms=8184\nRunning\nbak ?\nnew fleetd 0.1.0+g56782de"),
            ("?".to_string(), "56782de".to_string())
        );
        assert_eq!(swap_versions(""), ("?".to_string(), "?".to_string()));
    }

    #[test]
    fn swap_line_names_pushed_and_both_remote_versions() {
        let s = Swap {
            pushed: "56782de".into(),
            remote_before: "2e08d18".into(),
            remote_after: "56782de".into(),
        };
        assert_eq!(s.line(), "pushed 56782de, remote 2e08d18 -> 56782de");
    }

    #[test]
    fn remote_swap_script_probes_after_the_rename_and_never_aborts_on_the_bak() {
        let ld = "LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib";
        let s = remote_swap_script(".fleetd", ld);
        let mv = s.find("mv .fleetd/fleetd.new .fleetd/fleetd;").unwrap();
        let bak = s
            .find(&format!("echo \"bak $({})\";", bak_probe(".fleetd", ld)))
            .unwrap();
        let new = s.find("echo \"new $new\"").unwrap();
        assert!(mv < bak && bak < new, "versions are read after the swap: {s}");
        assert!(s.starts_with("set -e;"), "{s}");
        // The new binary's probe is a plain step: under set -e a binary that
        // cannot even print its version fails the round, as before.
        assert!(s.contains(&format!("new=$({ld} .fleetd/fleetd --version);")), "{s}");
        assert!(
            !s.contains('\''),
            "the script sits inside single quotes on the ssh command line: {s}"
        );
    }

    /// Run the `.bak` probe shape for real under `set -e`: the env assignment
    /// must reach the backup, and a backup that cannot run must read as `?`
    /// without aborting the chain.
    #[cfg(unix)]
    #[test]
    fn bak_probe_runs_the_backup_with_its_env_and_never_aborts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("fleetd-bak-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bak = dir.join("fleetd.bak");
        std::fs::write(&bak, "#!/bin/sh\necho \"fleetd 0.1.0+g$BAKPROBE\"\n").unwrap();
        std::fs::set_permissions(&bak, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |body: String| {
            let out = Command::new("bash")
                .arg("-c")
                .arg(body)
                .env_remove("BAKPROBE")
                .output()
                .unwrap();
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).replace(dir.to_str().unwrap(), "<dir>")
        };
        let probe = bak_probe(dir.to_str().unwrap(), "BAKPROBE=1234567");
        // The marker only shows up when the assignment reaches the backup.
        let out = run(format!("set -e; echo \"bak $({probe})\"; echo after"));
        assert_eq!(out, "bak fleetd 0.1.0+g1234567\nafter\n");
        // A missing backup: `?`, and the chain still reaches `after`.
        std::fs::remove_file(&bak).unwrap();
        let out = run(format!("set -e; echo \"bak $({probe})\"; echo after"));
        assert_eq!(out, "bak ?\nafter\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_swap_script_probes_only_the_version_face() {
        let s = windows_swap_script();
        let start = s.find("Start-Service FleetD };").unwrap();
        // Both read-backs go through Start-Process on the exact file, with a
        // bounded wait — never the call operator, which refuses a `.bak`
        // ("document", not in PATHEXT) and left every read-back `bak ?`.
        let bak = s
            .find("Start-Process -FilePath \"$d/fleetd.exe.bak\" -ArgumentList '--version'")
            .unwrap();
        let new = s
            .find("Start-Process -FilePath \"$d/fleetd.exe\" -ArgumentList '--version'")
            .unwrap();
        assert!(start < bak && bak < new, "{s}");
        assert_eq!(s.matches("WaitForExit(10000)").count(), 2, "{s}");
        assert!(!s.contains("& \"$d/"), "call operator on a swap name: {s}");
        assert!(s.contains("catch { Write-Output 'bak ?' }") && s.contains("catch { Write-Output 'new ?' }"));
        assert!(
            !s.contains("tray.exe\" --version"),
            "tray.exe has no version face and must never be probed: {s}"
        );
    }
}
