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
//! `update_applied` / `update_rollback` land in the events table. The serve's
//! own 6-hourly tick (`auto_tick`, also `update --auto` by hand) follows the
//! local path with one more rule: the checkout is derived from the binary,
//! never the cwd, and a failure before the swap started never rolls back.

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

/// The checkout `update local` pulls and builds when the binary does not sit
/// in one: the flagship's main checkout, whose `target/release` the systemd
/// unit runs.
pub const LOCAL_REPO: &str = "/home/cui/workspaces/fleetd";

/// The flagship's production binary: the systemd unit's ExecStart target and
/// the command path the scheduled jobs invoke (taskwatch x27, queue-snapshot,
/// load-sample, infra-watch, resources probe, ...). One literal, here — the
/// guard in `infra::check_round` watches it as a pseudo-host, and the doc
/// (`docs/flagship-binary.md`) records who leans on it.
///
/// It was deleted once: the 03:00 cleanup job swept the target dir on 12-02,
/// the unit could not have restarted, and every job naming the path failed
/// for 15 minutes until the same-hash artifact was put back
/// (docs/evidence/incident-20261202-flagship-binary-swept/). The scripts are
/// excluded now; moving the binary out of workspaces (e.g. ~/.fleetd/bin)
/// remains the root fix and is blocked on the user's call (unit edit +
/// daemon-reload).
pub const FLAGSHIP_BINARY: &str = "/home/cui/workspaces/fleetd/target/release/fleetd";

/// The checkout a fleetd binary was built from: cargo puts it at
/// `<repo>/target/<profile>/fleetd`, so three levels up is the repo — as long
/// as that dir has a Cargo.toml. `/usr/bin`, a scratch copy or a `.bak` falls
/// back to `fallback`. Derived from the binary, never from the cwd: the
/// serve's cwd is whatever the unit's is ($HOME, there is no
/// WorkingDirectory), and every git call that ran there failed — the
/// 6-hourly tick's `ls-remote origin` never once succeeded
/// ("'origin' does not appear to be a git repository", 11-30 → 12-01).
pub(crate) fn repo_of(binary: &std::path::Path, fallback: &std::path::Path) -> std::path::PathBuf {
    let candidate = binary
        .parent()
        .and_then(|profile| profile.parent())
        .and_then(|target| target.parent());
    match candidate {
        Some(repo) if repo.join("Cargo.toml").is_file() => repo.to_path_buf(),
        _ => fallback.to_path_buf(),
    }
}

/// The checkout this binary's update face works on (see `repo_of`).
pub fn local_repo() -> std::path::PathBuf {
    std::env::var_os("FLEETD_UPDATE_REPO")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| repo_of(&built_binary(), std::path::Path::new(LOCAL_REPO)))
}

/// `git -C <repo> …`: this module's git calls run in the checkout, not in
/// whatever cwd the serve or the CLI happened to start in.
fn git_in(repo: &std::path::Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("git").arg("-C").arg(repo).args(args).output()
}

/// Read origin/main's tip. Explicit network failure — `--check` must say so
/// rather than half-update.
pub fn origin_head() -> Result<String> {
    origin_head_in(&local_repo())
}

fn origin_head_in(repo: &std::path::Path) -> Result<String> {
    let out = git_in(repo, &["ls-remote", "origin", "refs/heads/main"])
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

/// Uncommitted changes in the checkout: someone is working there, and the
/// tick must neither pull nor rebuild under them. Unknown (git failed) reads
/// as dirty — the tick defers, it never guesses.
fn tree_dirty_in(repo: &std::path::Path) -> bool {
    git_in(repo, &["status", "--porcelain"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(true)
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
        git_in(&local_repo(), &["rev-list", &format!("{BUILD_HASH}..origin/main")])
            .ok()
            .filter(|o| o.status.success())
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
/// an idle fleet and an idle checkout (live work is never interrupted, a
/// dirty tree is never pulled or rebuilt under, the tick defers), then
/// pull + rebuild + restart. Only a failure after the swap started rolls
/// the local binary back: a failed check touched nothing, and the `.bak` on
/// disk may well be older than the running image — on 2026-12-01 22:49 that
/// arm replaced a v14 binary with the v13 `.bak` of 07:44 (see the incident
/// record docs/evidence/incident-20261202-ledger-v14/).
pub fn auto_tick() -> String {
    let c = match check() {
        Ok(c) => c,
        Err(e) => return format!("check failed, binary untouched: {e:#}"),
    };
    match tick_plan(c.up_to_date, live_load(), tree_dirty_in(&local_repo())) {
        TickPlan::UpToDate => format!("up to date ({})", c.build_hash),
        TickPlan::DeferBusy(running, queued) => format!(
            "behind {} but busy, deferred ({} running, {} queued)",
            c.origin_main, running, queued
        ),
        TickPlan::DeferDirty => {
            format!("behind {} but working tree dirty, deferred", c.origin_main)
        }
        TickPlan::Update => update_local_guarded(true).unwrap_or_else(|line| line),
    }
}

/// What the tick does with a successful check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickPlan {
    UpToDate,
    DeferBusy(u64, u64),
    DeferDirty,
    Update,
}

/// The tick's decision, as a pure function of its three facts. An
/// unreachable machine face (`live_load` None) does not block — the CLI
/// path treats it the same way.
pub(crate) fn tick_plan(up_to_date: bool, live: Option<(u64, u64)>, dirty: bool) -> TickPlan {
    if up_to_date {
        TickPlan::UpToDate
    } else if let Some((running, queued)) = live.filter(|(r, q)| r + q > 0) {
        TickPlan::DeferBusy(running, queued)
    } else if dirty {
        TickPlan::DeferDirty
    } else {
        TickPlan::Update
    }
}

/// `update_local` under the tick's rollback rule: the three steps as
/// closures, so the rule itself is testable without touching a binary.
fn update_local_guarded(restart: bool) -> Result<String, String> {
    update_local_guarded_at(&built_binary(), restart).map(|swap| format!("updated {}", swap.line()))
}

/// [`update_local_guarded`] against an explicit active path: the path is
/// captured ONCE, before any step runs. A restart hook may rename the
/// binary mid-flow (a corrupting hook does exactly that), and
/// `/proc/self/exe` FOLLOWS the rename — a rollback that re-reads
/// current_exe afterwards would restore over the renamed side file and
/// leave the corrupt image live (observed in the drain acceptance,
/// 2026-12-03: the restore landed on `fleetd.good`, the empty file stayed
/// active). The caller's capture is the truth.
fn update_local_guarded_at(active: &std::path::Path, restart: bool) -> Result<Swap, String> {
    let bak = active.with_extension("bak");
    let active = active.to_path_buf();
    guarded_rollback(
        || backup_active(&active, &bak),
        || update_local_backed_up(&active, &bak, restart),
        || rollback_at(&active, false),
    )
}

/// The tick's rollback rule. Rollback runs only when the update step fails
/// AFTER the backup succeeded: a failed backup has touched nothing, and the
/// `.bak` left over from an earlier update may be older than the running
/// image — on 2026-12-01 22:49 an unconditional rollback put a 07:44 v13
/// `.bak` over a v14 binary (the serve kept running; the next restart would
/// have refused the ledger). Only a `.bak` this tick just wrote is known to
/// be the image that was in service a moment ago.
fn guarded_rollback(
    backup: impl FnOnce() -> Result<()>,
    update: impl FnOnce() -> Result<Swap>,
    rollback: impl FnOnce() -> Result<()>,
) -> Result<Swap, String> {
    if let Err(e) = backup() {
        return Err(format!(
            "update failed before the backup, binary untouched: {e:#}"
        ));
    }
    match update() {
        Ok(swap) => Ok(swap),
        Err(e) => match rollback() {
            Ok(()) => Err(format!("update failed, rolled back: {e:#}")),
            Err(rb) => Err(format!("update failed AND rollback failed: {e:#} | {rb:#}")),
        },
    }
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

// --- graceful upgrade: drain + health probe (VERSION-NEGOT-001) ----------
//
// `update --drain` composes the pieces the plain update already had:
// pause dispatch (the queue's drain flag, surfaced as a Paused gate on
// the local host), wait for in-flight jobs to finish, guarded swap,
// then a health probe that rolls back automatically when the new serve
// does not come up healthy. Env hooks (FLEETD_RESTART_CMD,
// FLEETD_ALIVE_CMD, FLEETD_HEALTH_PORT) let a test drive the whole flow
// against an isolated serve without touching the real unit.

/// Default ceiling on the drain wait (`--drain-timeout`): ten minutes of
/// in-flight grace before the update gives up and resumes dispatch.
pub const DEFAULT_DRAIN_TIMEOUT_SECS: u64 = 600;

/// The health-probe window: how long a restarted serve has to answer
/// healthy before the rollback fires. Sixty seconds covers a systemd
/// restart plus a schema check on every ledger face.
pub const HEALTH_PROBE_WINDOW_SECS: u64 = 60;

/// Flip the queue's dispatch-drain flag. The `since` stamp is only
/// meaningful when switching on.
fn set_drain(on: bool) -> Result<()> {
    let c = store::ledger::open()?;
    store::queue::drain_set(&c, on, store::loadsample::now_secs())
}

/// The local restart command: FLEETD_RESTART_CMD overrides the real unit
/// restart (an isolated serve under test restarts through its own
/// command); the default bounces the flagship's systemd unit.
fn restart_cmd() -> String {
    std::env::var("FLEETD_RESTART_CMD")
        .unwrap_or_else(|_| "systemctl --user restart fleetd".to_string())
}

/// Wait until no claimed/delivered job remains (review rows are not
/// in-flight work — the verdict gate owns them). Polls every 2 s up to
/// `timeout`; true when drained, false when the wait ran out.
pub fn wait_drained(timeout: std::time::Duration) -> bool {
    wait_drained_on(
        || {
            store::ledger::open()
                .and_then(|c| store::queue::active_count(&c))
                .unwrap_or(1)
        },
        timeout,
        std::time::Duration::from_secs(2),
    )
}

/// [`wait_drained`] against an explicit active-count source and poll
/// interval — the testable core (the real one is the ledger count).
pub fn wait_drained_on<F: Fn() -> i64>(
    active: F,
    timeout: std::time::Duration,
    poll: std::time::Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if active() == 0 {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}

/// Read one response from the local health interfaces.
fn http_health_body(port: u16, path: &str) -> Option<String> {
    use std::io::{Read, Write};
    let timeout = std::time::Duration::from_secs(3);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = String::new();
    stream.take(4 * 1024 * 1024).read_to_string(&mut response).ok()?;
    let (headers, body) = response.split_once("\r\n\r\n")?;
    let mut status = headers.lines().next()?.split_whitespace();
    match (status.next(), status.next()) {
        (Some("HTTP/1.0" | "HTTP/1.1"), Some("200")) => Some(body.to_string()),
        _ => None,
    }
}

fn http_load_ok(port: u16) -> bool {
    http_health_body(port, "/v1/load").is_some()
}

fn status_matches(body: &str, expected: &str) -> bool {
    let Ok(status) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let schema = &status["schema"];
    expected != "?"
        && expected != "unknown"
        && status["build_hash"].as_str() == Some(expected)
        && schema["mode"].as_str() == Some("normal")
        && schema["db"].as_i64().is_some()
        && schema["db"] == schema["binary"]
}

/// A healthy restart serves the expected build and a read-write ledger.
fn health_probe(window: std::time::Duration, expected: &str) -> Result<(), String> {
    let port: u16 = std::env::var("FLEETD_HEALTH_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(fleetd_core::config::DEFAULT_PORT);
    let alive_cmd = std::env::var("FLEETD_ALIVE_CMD")
        .unwrap_or_else(|_| "systemctl --user is-active --quiet fleetd".to_string());
    let deadline = std::time::Instant::now() + window;
    loop {
        let alive = Command::new("bash")
            .arg("-c")
            .arg(&alive_cmd)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let status = http_health_body(port, "/v1/status");
        let correct = status.as_deref().is_some_and(|body| status_matches(body, expected));
        let load = correct && http_load_ok(port);
        if alive && load {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "health probe (port {port}): alive={alive}, expected build={expected}, matching build and writable schema={correct}, /v1/load healthy={load}"
            ));
        }
        std::thread::sleep(std::time::Duration::from_secs(3).min(deadline.saturating_duration_since(std::time::Instant::now())));
    }
}

/// `update --drain`: pause dispatch, wait for in-flight to finish (up to
/// `drain_timeout_secs`), guarded swap, then — when we restarted — the
/// health probe with automatic rollback. The drain flag is cleared on
/// every exit path; the restarted serve also clears it at boot, so a
/// crash mid-update can never leave dispatch paused forever.
pub fn update_local_drained(drain_timeout_secs: u64, restart: bool) -> Result<String, String> {
    // Capture the active image's path ONCE, before anything mutates it: a
    // restart hook may rename the file mid-flow and /proc/self/exe would
    // follow the rename (see update_local_guarded_at).
    let active = built_binary();
    set_drain(true).map_err(|e| format!("drain flag: {e:#}"))?;
    note("drain_started", "update --drain: dispatch paused, waiting for in-flight");
    if !wait_drained(std::time::Duration::from_secs(drain_timeout_secs)) {
        let _ = set_drain(false);
        note(
            "drain_timeout",
            "in-flight jobs did not finish in time; update aborted, dispatch resumed",
        );
        return Err(format!(
            "drain timeout after {drain_timeout_secs}s: in-flight jobs still running, update aborted, dispatch resumed"
        ));
    }
    let outcome = update_local_guarded_at(&active, restart);
    if outcome.is_err() || !restart {
        // The guarded update already rolled itself back on its own
        // failure; without a restart there is no new process to probe.
        let _ = set_drain(false);
        return outcome.map(|swap| format!("updated {}", swap.line()));
    }
    let swap = outcome?;
    let line = format!("updated {}", swap.line());
    match health_probe(std::time::Duration::from_secs(HEALTH_PROBE_WINDOW_SECS), &swap.pushed) {
        Ok(()) => {
            note("update_healthy", &format!("{} (probe passed)", line));
            Ok(line)
        }
        Err(probe) => {
            note(
                "update_rollback_auto",
                &format!("{probe}; swapping the .bak back"),
            );
            match rollback_at(&active, true) {
                Ok(()) => match health_probe(std::time::Duration::from_secs(HEALTH_PROBE_WINDOW_SECS), &swap.remote_before)
                {
                    Ok(()) => Err(format!(
                        "update unhealthy after swap, rolled back, serve healthy again: {probe}"
                    )),
                    Err(rb) => Err(format!(
                        "update unhealthy after swap, rolled back but STILL unhealthy: {probe} | {rb}"
                    )),
                },
                Err(rb) => Err(format!(
                    "update unhealthy after swap AND rollback failed: {probe} | {rb:#}"
                )),
            }
        }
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

/// Local update builds in the checkout and publishes to the running
/// binary's path. The `.bak` keeps the pre-update binary for
/// `update --rollback`. The swap is read off the files, not off this CLI's
/// build hash (see `Swap`). Two steps, so the tick can tell "nothing touched
/// yet" from "the pre-update image is in `.bak`": the backup, then the rest.
pub fn update_local(restart: bool) -> Result<Swap> {
    let active = built_binary();
    let bak = active.with_extension("bak");
    backup_active(&active, &bak)?;
    update_local_backed_up(&active, &bak, restart)
}

/// Copy the active binary to `.bak` — the pre-update image. No active binary
/// (a scratch build never installed) leaves any old `.bak` alone. A copy
/// that fails part-way removes the partial file: a truncated `.bak` is
/// worse than none, the next rollback would install it.
fn backup_active(active: &std::path::Path, bak: &std::path::Path) -> Result<()> {
    if !active.exists() {
        return Ok(());
    }
    if let Err(e) = std::fs::copy(active, bak) {
        let _ = std::fs::remove_file(bak);
        return Err(e)
            .with_context(|| format!("backup {} -> {}", active.display(), bak.display()));
    }
    Ok(())
}

/// Pull, rebuild, restart, report — after `backup_active`.
fn update_local_backed_up(
    active: &std::path::Path,
    bak: &std::path::Path,
    restart: bool,
) -> Result<Swap> {
    let repo = local_repo();
    let pull = git_in(&repo, &["pull", "--ff-only"]).context("start git pull")?;
    anyhow::ensure!(
        pull.status.success(),
        "git pull failed: {}",
        String::from_utf8_lossy(&pull.stderr).trim()
    );
    let head = git_in(&repo, &["rev-parse", "--short", "HEAD"]).context("read source revision")?;
    anyhow::ensure!(head.status.success(), "cannot read fleetd source revision");
    let pushed = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let artifact = cargo_release(&repo)?;
    let candidate = version_of(&artifact);
    anyhow::ensure!(
        candidate != "?" && candidate == pushed,
        "release binary reports {candidate}, expected {pushed}"
    );
    publish_release(&artifact, active)?;
    let swap = Swap {
        pushed,
        remote_before: version_of(bak),
        remote_after: candidate,
    };
    // Recorded before the restart: from the serve's own tick the restart
    // ends this process, and the event must still land.
    note(
        "update_applied",
        &format!("local {} restart={restart}", swap.line()),
    );
    if restart {
        sh(&restart_cmd()).context("restart fleetd")?;
    }
    Ok(swap)
}

/// Cargo reports the actual artifact path, including custom target dirs.
fn cargo_release(repo: &std::path::Path) -> Result<std::path::PathBuf> {
    let out = Command::new("cargo")
        .current_dir(repo)
        .args(["build", "--release", "--bin", "fleetd", "--message-format=json-render-diagnostics"])
        .output()
        .context("start cargo build")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        let diagnostics = stdout.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter_map(|message| message["message"]["rendered"].as_str().map(str::to_owned))
            .collect::<Vec<_>>().join("");
        bail!("release build failed: {}{diagnostics}", String::from_utf8_lossy(&out.stderr));
    }
    cargo_fleetd_artifact(&stdout).context("Cargo did not report a fleetd executable")
}

fn cargo_fleetd_artifact(stdout: &str) -> Option<std::path::PathBuf> {
    stdout.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact"
                && message["target"]["name"] == "fleetd"
                && message["target"]["kind"].as_array().is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .filter_map(|message| message["executable"].as_str().map(std::path::PathBuf::from))
        .last()
}

/// Stage beside the service binary so publishing is an atomic rename
/// even when the checkout and the install live on different filesystems.
fn publish_release(artifact: &std::path::Path, active: &std::path::Path) -> Result<()> {
    let artifact_path = artifact.canonicalize()?;
    if active.canonicalize().ok().as_ref() == Some(&artifact_path) {
        return Ok(());
    }
    let staged = active.with_extension(format!("new-{}-{}", std::process::id(), now_nanos()));
    let result = (|| {
        std::fs::copy(artifact, &staged).context("stage release binary")?;
        std::fs::OpenOptions::new().write(true).open(&staged)?.sync_all()?;
        std::fs::rename(&staged, active).context("publish release binary")
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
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
        // The CLI entry: current_exe is the active image as long as nothing
        // renamed it this process's lifetime. A flow that mutates the
        // binary uses [`rollback_at`] with its own capture instead.
        "local" => rollback_at(&built_binary(), restart),
        _ => rollback_remote(host, restart),
    }
}

/// Restore the `.bak` next to `active` over `active`, optionally
/// restarting. The path is the caller's capture — see
/// [`update_local_guarded_at`] for why it must not be re-derived from
/// current_exe mid-flow.
pub fn rollback_at(active: &std::path::Path, restart: bool) -> Result<()> {
    let bak = active.with_extension("bak");
    if !bak.exists() {
        bail!("no {} — nothing to roll back to", bak.display());
    }
    // Rename, not copy: the running serve executes this exact file,
    // and Linux refuses to write a busy executable (Text file busy).
    let staged = active.with_extension("bak.rollback");
    std::fs::copy(&bak, &staged).context("stage backup for rollback")?;
    std::fs::rename(&staged, active).context("restore backup over active binary")?;
    if restart {
        sh(&restart_cmd()).context("restart fleetd")?;
    }
    note("update_rollback", &format!("{} restart={restart}", active.display()));
    Ok(())
}

fn rollback_remote(host: &str, restart: bool) -> Result<()> {
    let dir = ".fleetd";
    let ld = "LD_LIBRARY_PATH=$HOME/.fleetd/runtime/lib";
    let mut script =
        format!("set -e; cp {dir}/fleetd.bak {dir}/fleetd; {ld} {dir}/fleetd --version");
    if restart {
        script.push_str(&format!("; {}", remote_restart_script(dir, ld)));
    }
    sh(&format!("ssh -o BatchMode=yes {host} '{script}'"))
        .with_context(|| format!("rollback on {host}"))?;
    note("update_rollback", &format!("{host} restart={restart}"));
    Ok(())
}

/// The rolling nightly channel (DIST-SH-WINGET ④, 2026-12-04): what
/// `install.sh` installs from, `selfupdate` updates from — download,
/// verify sha256 against the published manifest, swap in place with one
/// `.bak`. No checkout and no cargo: this is the installed-node face;
/// the build-based `update` stays the flagship/dev face.
pub const DEFAULT_CHANNEL_BASE: &str =
    "https://github.com/cuihairu/fleetd/releases/download/nightly";

/// The asset names for this machine shape (the artifacts the dist and
/// windows workflows publish).
fn channel_assets() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("fleetd.exe", "SHA256SUMS-windows.txt")
    } else {
        ("fleetd-linux-gnu.tar.gz", "SHA256SUMS-linux.txt")
    }
}

/// The manifest line for `asset`: `<hash>  <name>`; None when the
/// manifest does not carry it (a manifest that names nothing for us is
/// a refusal, never a skip).
pub fn sums_find(sums: &str, asset: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next()?.trim().to_string();
        let name = parts.next()?.trim();
        if name == asset && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash);
        }
    }
    None
}

/// sha256 of `path` through the platform tool (no crypto dep for one
/// hash: `sha256sum` on linux, PowerShell Get-FileHash on windows).
fn sha256_of(path: &std::path::Path) -> Result<String> {
    let out = if cfg!(windows) {
        Command::new("powershell")
            .args(["-NoProfile", "-Command", &format!(
                "(Get-FileHash -Algorithm SHA256 '{}').Hash.ToLower()",
                path.display()
            )])
            .output()?
    } else {
        Command::new("sha256sum").arg(path).output()?
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let hash = text.split_whitespace().next().unwrap_or("").to_string();
    if hash.len() != 64 {
        bail!("sha256 probe of {} produced no hash", path.display());
    }
    Ok(hash)
}

fn channel_fetch(base: &str, file: &str, dest: &std::path::Path) -> Result<()> {
    let url = format!("{base}/{file}");
    let out = Command::new("curl")
        .args(["-fsSL", &url, "-o"])
        .arg(dest)
        .output()
        .context("run curl")?;
    if !out.status.success() {
        bail!(
            "download {url} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// One channel selfupdate. `Ok(summary)` carries the before → after
/// version line (or the check-only verdict).
pub fn channel_self_update(base: &str, check_only: bool) -> Result<String> {
    let exe = std::env::current_exe().context("resolve the running binary")?;
    let (asset, sums_name) = channel_assets();
    let tmp = std::env::temp_dir().join(format!(
        "fleetd-selfupdate-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    std::fs::create_dir_all(&tmp).context("create selfupdate temp dir")?;
    channel_fetch(base, asset, &tmp.join(asset))?;
    channel_fetch(base, sums_name, &tmp.join(sums_name))?;
    let sums = std::fs::read_to_string(tmp.join(sums_name)).context("read the sums manifest")?;
    let want = sums_find(&sums, asset)
        .with_context(|| format!("manifest {sums_name} does not carry {asset}"))?;
    let got = sha256_of(&tmp.join(asset))?;
    if want != got {
        bail!("sha256 mismatch for {asset}: manifest {want}, downloaded {got}");
    }
    let packed = if cfg!(windows) { None } else {
        let st = Command::new("tar")
            .args(["-xzf"])
            .arg(tmp.join(asset))
            .arg("-C")
            .arg(&tmp)
            .status()
            .context("run tar")?;
        if !st.success() {
            bail!("tar extract failed ({})", st);
        }
        Some(tmp.join("fleetd"))
    };
    let new_bin = if cfg!(windows) { tmp.join(asset) } else {
        packed.with_context(|| "linux asset must unpack to fleetd")?
    };
    let after_probe = version_of(&new_bin);
    if check_only {
        let _ = std::fs::remove_dir_all(&tmp);
        return Ok(format!(
            "check: channel {base} offers {after_probe} (this binary: {})",
            version_of(&exe)
        ));
    }
    let before = version_of(&exe);
    let bak = exe.with_extension("bak");
    // One .bak, then the rename dance: the window where the binary is
    // missing is one rename (unix both steps; windows renames a running
    // exe fine). A new binary that cannot even say --version rolls back.
    // Compile-time gate, not `if cfg!(unix)`: the import and `from_mode`
    // only exist on unix, and the windows build still has to typecheck.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new_bin, std::fs::Permissions::from_mode(0o755))
            .context("chmod the new binary")?;
    }
    let probed_ok = after_probe != "?";
    std::fs::rename(&exe, &bak).with_context(|| format!("move {} to .bak", exe.display()))?;
    let swapped = std::fs::rename(&new_bin, &exe);
    if let Err(e) = swapped {
        let _ = std::fs::rename(&bak, &exe);
        bail!("place the new binary: {e:#} (old binary restored)");
    }
    // The bundled runtime rides the swap (DIST-SH-WINGET self-contained
    // face): a linux tarball carrying libpython and the runtime/ stdlib
    // tree must land them beside the exe — DT_RPATH $ORIGIN resolves the
    // .so there, and a node without a system libpython3.14 cannot boot the
    // swapped binary without it. Best-effort: an older channel tarball
    // without the bundle skips cleanly, and a failed move surfaces as the
    // --version probe below (rollback).
    if !cfg!(windows) {
        let bundled = tmp.join("libpython3.14.so.1.0");
        if bundled.is_file() {
            let dest = exe.with_file_name("libpython3.14.so.1.0");
            std::fs::rename(&bundled, &dest)
                .with_context(|| format!("place the bundled runtime at {}", dest.display()))?;
        }
        let runtime = tmp.join("runtime");
        if runtime.is_dir() {
            let dest = exe.with_file_name("runtime");
            copy_dir_all(&runtime, &dest)
                .with_context(|| format!("place the bundled runtime tree at {}", dest.display()))?;
        }
    }
    if !probed_ok || version_of(&exe) == "?" {
        let _ = std::fs::rename(&exe, &new_bin);
        let _ = std::fs::rename(&bak, &exe);
        bail!("new binary failed the --version probe — rolled back to {before}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
    let hint = if cfg!(windows) {
        " (windows: restart the service to run it — `fleetd serve uninstall && fleetd serve install`, or sc stop/start FleetD)"
    } else {
        " (linux: restart the unit if one points here — `fleetd serve install` idempotent)"
    };
    Ok(format!("selfupdate: {before} -> {} from {base}{hint}", version_of(&exe)))
}

/// Recursive copy for the bundled runtime tree: tmp (/tmp) and the exe
/// (~/.local/bin) usually live on different filesystems, so a rename
/// cannot carry the directory — walk and copy instead.
fn copy_dir_all(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dest.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_find_picks_the_asset_line_and_refuses_junk() {
        let sums = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  fleetd-linux-gnu.tar.gz\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  SHA256SUMS-linux.txt\n";
        assert_eq!(
            sums_find(sums, "fleetd-linux-gnu.tar.gz").as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        assert_eq!(sums_find(sums, "SHA256SUMS-linux.txt").as_deref(), Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert_eq!(sums_find(sums, "no-such-asset"), None);
        // A wrong-length hash is junk, not a match.
        let short = "abc  fleetd-linux-gnu.tar.gz\n";
        assert_eq!(sums_find(short, "fleetd-linux-gnu.tar.gz"), None);
    }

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
            on_disk_path(PathBuf::from(format!("{FLAGSHIP_BINARY} (deleted)"))),
            PathBuf::from(FLAGSHIP_BINARY)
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
    fn flagship_binary_is_the_local_repo_build_output() {
        // Two literals for one fact must not drift: the unit and the jobs
        // point at FLAGSHIP_BINARY, the update face builds into
        // LOCAL_REPO/target/release.
        assert_eq!(
            std::path::Path::new(FLAGSHIP_BINARY),
            std::path::Path::new(LOCAL_REPO).join("target/release/fleetd")
        );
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

    /// A fresh temp dir per test (tests run in parallel: a shared name is a
    /// race).
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-selfupdate-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &std::path::Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"").unwrap();
    }

    fn have_git() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn cargo_fleetd_artifact_selects_the_binary_under_a_custom_target_dir() {
        let messages = r#"
{"reason":"compiler-artifact","target":{"name":"fleetd","kind":["lib"]},"executable":null}
{"reason":"compiler-artifact","target":{"name":"fleetd-tray","kind":["bin"]},"executable":"/built/fleetd-tray"}
{"reason":"compiler-artifact","target":{"name":"fleetd","kind":["bin"]},"executable":"/custom target/release/fleetd"}
{"reason":"build-finished","success":true}
"#;
        assert_eq!(
            cargo_fleetd_artifact(messages),
            Some(std::path::PathBuf::from("/custom target/release/fleetd"))
        );
        assert!(cargo_fleetd_artifact("not cargo JSON").is_none());
    }

    #[test]
    fn release_publish_updates_only_the_stable_binary() {
        let tmp = std::env::temp_dir().join(format!("fleetd-stable-release-{}-{}", std::process::id(), now_nanos()));
        std::fs::create_dir_all(&tmp).unwrap();
        let artifact = tmp.join("cargo-artifact");
        let active = tmp.join("installed-fleetd");
        std::fs::write(&artifact, b"candidate").unwrap();
        std::fs::write(&active, b"running").unwrap();
        publish_release(&artifact, &active).unwrap();
        assert_eq!(std::fs::read(&active).unwrap(), b"candidate");
        assert_eq!(std::fs::read(&artifact).unwrap(), b"candidate");
        publish_release(&artifact, &artifact).unwrap();
        std::fs::remove_file(&active).unwrap();
        publish_release(&artifact, &active).unwrap();
        assert_eq!(std::fs::read(&active).unwrap(), b"candidate");
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn repo_of_reads_the_cargo_layout_three_levels_up() {
        use std::path::Path;
        let tmp = scratch("repo-of");
        let repo = tmp.join("fleetd");
        touch(&repo.join("Cargo.toml"));
        let fallback = Path::new("/fallback/checkout");
        // target/<profile>/fleetd -> the repo with the Cargo.toml above it.
        for profile in ["release", "debug"] {
            assert_eq!(
                repo_of(&repo.join("target").join(profile).join("fleetd"), fallback),
                repo
            );
        }
        // The .bak next to it sits in the same layout.
        assert_eq!(repo_of(&repo.join("target/release/fleetd.bak"), fallback), repo);
        // Installed outside a checkout, or a tree without a Cargo.toml:
        // the fallback, never a guess.
        assert_eq!(repo_of(Path::new("/usr/bin/fleetd"), fallback), fallback);
        assert_eq!(
            repo_of(&tmp.join("elsewhere/target/release/fleetd"), fallback),
            fallback
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tick_plan_reports_defers_or_updates() {
        assert_eq!(tick_plan(true, None, true), TickPlan::UpToDate);
        assert_eq!(tick_plan(true, Some((3, 2)), true), TickPlan::UpToDate);
        // Live work defers, whatever the tree looks like.
        assert_eq!(tick_plan(false, Some((2, 1)), false), TickPlan::DeferBusy(2, 1));
        assert_eq!(tick_plan(false, Some((2, 1)), true), TickPlan::DeferBusy(2, 1));
        // Idle, or no face at all: a dirty checkout still defers.
        assert_eq!(tick_plan(false, Some((0, 0)), true), TickPlan::DeferDirty);
        assert_eq!(tick_plan(false, None, true), TickPlan::DeferDirty);
        // Idle and clean: update. An unreachable face does not block.
        assert_eq!(tick_plan(false, Some((0, 0)), false), TickPlan::Update);
        assert_eq!(tick_plan(false, None, false), TickPlan::Update);
    }

    #[test]
    fn tree_dirty_in_reads_a_checkout_and_calls_unknown_dirty() {
        if !have_git() {
            eprintln!("git missing; skipped");
            return;
        }
        let tmp = scratch("tree-dirty");
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        // Fresh init, no commit yet: nothing to report, clean.
        assert!(!tree_dirty_in(&repo));
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert!(tree_dirty_in(&repo), "an untracked file is dirty");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        assert!(!tree_dirty_in(&repo), "committed: clean");
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n# edited\n").unwrap();
        assert!(tree_dirty_in(&repo), "an edited tracked file is dirty");
        // Not a checkout at all: unknown reads as dirty, the tick defers.
        assert!(tree_dirty_in(&tmp.join("no-such-dir")));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// The tick's git calls run in the checkout, not in the process's cwd.
    /// This test's cwd is the crate dir inside the real fleetd checkout —
    /// whose origin has a `main` too — so the cwd answer and the `-C` answer
    /// differ, and only the latter is the temp repo's sha.
    #[test]
    fn origin_head_runs_git_in_the_checkout_not_in_the_cwd() {
        if !have_git() {
            eprintln!("git missing; skipped");
            return;
        }
        let tmp = scratch("origin-head");
        let origin = tmp.join("origin.git");
        let work = tmp.join("work");
        let run_in = |dir: &std::path::Path, args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run_in(&tmp, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        run_in(&tmp, &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]);
        std::fs::write(work.join("Cargo.toml"), "[workspace]\n").unwrap();
        run_in(&work, &["add", "."]);
        run_in(&work, &["commit", "-q", "-m", "init"]);
        run_in(&work, &["push", "-q", "origin", "HEAD:main"]);
        let short: String = run_in(&work, &["rev-parse", "HEAD"])
            .chars()
            .take(7)
            .collect();
        assert_eq!(origin_head_in(&work).unwrap(), short);
        // What the old cwd-relative call would have answered when this tree
        // has an origin: the real fleetd main — never the temp sha.
        let cwd = Command::new("git")
            .args(["ls-remote", "origin", "refs/heads/main"])
            .output()
            .unwrap();
        if cwd.status.success() {
            let cwd_head: String = String::from_utf8_lossy(&cwd.stdout).chars().take(7).collect();
            assert_ne!(cwd_head, short, "the temp sha must not be the cwd repo's");
        }
        // No checkout there: a named failure, never a half answer.
        let err = origin_head_in(std::path::Path::new("/nonexistent/fleetd"))
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("cannot reach origin:"), "{err}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn guarded_rollback_only_rolls_back_after_the_backup() {
        use std::cell::Cell;
        let rolled = Cell::new(0);
        let swap = || {
            Ok(Swap {
                pushed: "1111111".into(),
                remote_before: "0000000".into(),
                remote_after: "1111111".into(),
            })
        };
        let roll_back = || {
            rolled.set(rolled.get() + 1);
            Ok(())
        };
        // Backup fails: nothing was touched, and a stale .bak stays put.
        let out = guarded_rollback(|| bail!("disk full"), swap, roll_back).unwrap_err();
        assert_eq!(out, "update failed before the backup, binary untouched: disk full");
        assert_eq!(rolled.get(), 0);
        // Update fails after the backup: the .bak written a moment ago goes back.
        let out = guarded_rollback(|| Ok(()), || bail!("pull failed"), roll_back).unwrap_err();
        assert_eq!(out, "update failed, rolled back: pull failed");
        assert_eq!(rolled.get(), 1);
        // Rollback fails too: both reasons on one line.
        let out = guarded_rollback(|| Ok(()), || bail!("pull failed"), || bail!("no .bak"))
            .unwrap_err();
        assert_eq!(out, "update failed AND rollback failed: pull failed | no .bak");
        // Success: the swap line, no rollback.
        let out = guarded_rollback(|| Ok(()), swap, roll_back).unwrap();
        assert_eq!(out.line(), "pushed 1111111, remote 0000000 -> 1111111");
        assert_eq!(rolled.get(), 1);
    }

    /// The drain wait: zero in-flight returns immediately, a stuck count
    /// runs out the clock. Short poll so the timeout case is fast.
    #[test]
    fn wait_drained_on_returns_on_zero_and_times_out_on_a_stuck_count() {
        let started = std::time::Instant::now();
        assert!(wait_drained_on(
            || 0,
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(10)
        ));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        // Stuck at one: the timeout decides, not the count.
        let started = std::time::Instant::now();
        assert!(!wait_drained_on(
            || 1,
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(50)
        ));
        assert!(started.elapsed() >= std::time::Duration::from_millis(300));
    }

    /// The drain flag itself: set, read back with the stamp, cleared. The
    /// isolated ledger pattern is the webhook tests' (FLEETD_DB to a
    /// scratch dir).
    #[test]
    fn drain_flag_sets_reads_and_clears_through_the_ledger() {
        let dir = std::env::temp_dir().join(format!("fleetd-drain-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        set_drain(true).unwrap();
        let since = store::ledger::open()
            .and_then(|c| store::queue::drain_since(&c))
            .unwrap()
            .expect("flag set with a stamp");
        assert!(since > 0);
        // The active count on an empty queue: drained at once.
        assert!(wait_drained(std::time::Duration::from_secs(5)));
        set_drain(false).unwrap();
        let cleared = store::ledger::open()
            .and_then(|c| store::queue::drain_since(&c))
            .unwrap();
        assert!(cleared.is_none(), "clear removes the flag: {cleared:?}");
        std::env::remove_var("FLEETD_DB");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_health_requires_expected_build_and_writable_schema() {
        let mut status = serde_json::json!({
            "build_hash": "abc1234",
            "schema": {"db": 21, "binary": 21, "mode": "normal"}
        });
        assert!(status_matches(&status.to_string(), "abc1234"));
        assert!(!status_matches(&status.to_string(), "ffc4321"));
        status["schema"]["mode"] = "read_only".into();
        assert!(!status_matches(&status.to_string(), "abc1234"));
        status["schema"]["mode"] = "normal".into();
        status["schema"]["db"] = 22.into();
        assert!(!status_matches(&status.to_string(), "abc1234"));
        status["schema"]["db"] = serde_json::Value::Null;
        assert!(!status_matches(&status.to_string(), "abc1234"));
    }

    /// The health probe's HTTP half: a listener answering 200 on /v1/load
    /// passes; a dead port does not. (The full probe with alive-command
    /// hooks is exercised by the isolated-serve acceptance run.)
    #[test]
    fn http_load_ok_reads_a_200_and_refuses_a_dead_port() {
        use std::io::{Read, Write};
        let ear = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = ear.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = ear.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf); // the request; the answer is fixed
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        assert!(http_load_ok(port));
        // A port with no listener: false, not a hang, not a panic.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        assert!(!http_load_ok(dead_port));
        // And a 500 answer is not healthy either.
        let ear = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let err_port = ear.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = ear.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 500 nope\r\nContent-Length: 0\r\n\r\n");
            }
        });
        assert!(!http_load_ok(err_port));
    }
}
