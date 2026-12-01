//! Build-artifact cleanup for the workspaces root (EXECUTOR-002): DESIGN
//! §3.5's three rules applied to cargo `target/` directories.
//!
//! 1. **Only our own kind of thing.** A candidate is a directory literally
//!    named `target` directly under a workspace that has a `Cargo.toml`.
//!    Nothing else under the root is even looked at — no `find -mtime
//!    -delete` sweep, which takes other people's files with it.
//! 2. **Active workspaces are never touched.** A live process whose cwd or
//!    executable sits under the workspace (a seat's agent, an editor, a
//!    cargo run, a serve started from that checkout), or a build younger
//!    than the idle window, keeps the target. Unknown reads as active.
//! 3. **Idempotent, reconcilable.** A scan is a dry run; every decision is
//!    in the report with its reason and size; `apply` removes exactly the
//!    `Delete` set and reports what it freed. A second run finds nothing.
//!
//! The flagship checkout is never a candidate (its `target/release` is the
//! systemd unit's binary): the caller lists it in `Opts::never`, along with
//! the checkout this very binary was built from.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// What a scan may do, and what it must leave alone.
#[derive(Debug, Clone)]
pub struct Opts {
    /// The workspaces root: `<home>/workspaces` (one checkout per seat or
    /// repo directly under it).
    pub root: PathBuf,
    /// A build younger than this keeps the target.
    pub idle: Duration,
    /// Checkouts that are never touched, however idle they look.
    pub never: Vec<PathBuf>,
    /// Targets below this are not worth a rebuild: skipped, listed.
    pub min_bytes: u64,
}

impl Opts {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Opts {
            root: root.into(),
            idle: Duration::from_secs(72 * 3600),
            never: Vec::new(),
            min_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// Why a target stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keep {
    /// In `Opts::never` (the flagship checkout, this binary's own).
    Protected,
    /// A live process has its cwd or executable under the workspace.
    LiveProcess,
    /// The newest build artifact is younger than the idle window.
    RecentBuild,
    /// Below `min_bytes`.
    Small,
}

impl Keep {
    pub fn reason(&self) -> &'static str {
        match self {
            Keep::Protected => "protected checkout",
            Keep::LiveProcess => "live process",
            Keep::RecentBuild => "recent build",
            Keep::Small => "small",
        }
    }
}

/// One `target/` directory and what the scan decided about it.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub workspace: PathBuf,
    pub target: PathBuf,
    pub bytes: u64,
    /// Newest mtime among the build bookkeeping dirs cargo touches on
    /// every build; None when none of them exists (reads as recent).
    pub last_build: Option<SystemTime>,
    pub decision: Result<(), Keep>,
}

/// Everything the scan found, biggest first.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub candidates: Vec<Candidate>,
}

impl Report {
    pub fn to_delete(&self) -> impl Iterator<Item = &Candidate> {
        self.candidates.iter().filter(|c| c.decision.is_ok())
    }
    pub fn delete_bytes(&self) -> u64 {
        self.to_delete().map(|c| c.bytes).sum()
    }
    pub fn keep_bytes(&self) -> u64 {
        self.candidates
            .iter()
            .filter(|c| c.decision.is_err())
            .map(|c| c.bytes)
            .sum()
    }
}

/// Scan with explicit process signals (tests pass synthetic lists).
pub fn scan_with(
    opts: &Opts,
    now: SystemTime,
    cwds: &[PathBuf],
    exes: &[PathBuf],
) -> Result<Report> {
    let root = opts
        .root
        .canonicalize()
        .with_context(|| format!("workspaces root {}", opts.root.display()))?;
    let never: Vec<PathBuf> = opts
        .never
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    let mut report = Report::default();
    for entry in std::fs::read_dir(&root).context("read workspaces root")? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue; // a symlinked checkout is someone else's business
        }
        let ws = entry.path();
        let target = ws.join("target");
        // Rule 1: a cargo workspace's target dir, nothing else.
        if !ws.join("Cargo.toml").is_file() || !target.is_dir() {
            continue;
        }
        let last_build = last_build(&target);
        let bytes = dir_size(&target);
        let decision = if never.iter().any(|n| ws.starts_with(n)) {
            Err(Keep::Protected)
        } else if under_any(&ws, cwds) || under_any(&ws, exes) {
            Err(Keep::LiveProcess)
        } else if recent(last_build, now, opts.idle) {
            Err(Keep::RecentBuild)
        } else if bytes < opts.min_bytes {
            Err(Keep::Small)
        } else {
            Ok(())
        };
        report.candidates.push(Candidate {
            workspace: ws,
            target,
            bytes,
            last_build,
            decision,
        });
    }
    report
        .candidates
        .sort_by_key(|c| std::cmp::Reverse(c.bytes));
    Ok(report)
}

/// Scan the real machine: process cwd/exe signals from /proc.
pub fn scan(opts: &Opts) -> Result<Report> {
    let (cwds, exes) = proc_signals();
    scan_with(opts, SystemTime::now(), &cwds, &exes)
}

/// Remove every `Delete` candidate. Returns the bytes freed and the
/// failures (path, error) — one unreachable dir must not stop the rest.
pub fn apply(report: &Report) -> (u64, Vec<(PathBuf, String)>) {
    let mut freed = 0u64;
    let mut failed = Vec::new();
    for c in report.to_delete() {
        match std::fs::remove_dir_all(&c.target) {
            Ok(()) => freed += c.bytes,
            Err(e) => failed.push((c.target.clone(), e.to_string())),
        }
    }
    (freed, failed)
}

/// The report as the CLI prints it: one line per target, then the totals.
pub fn format_report(report: &Report) -> String {
    let now = SystemTime::now();
    let mut out = String::new();
    for c in &report.candidates {
        let age = c
            .last_build
            .map(|t| format!("{:.1}h ago", age_hours(t, now)))
            .unwrap_or_else(|| "no build markers".into());
        match &c.decision {
            Ok(()) => out.push_str(&format!(
                "DELETE  {:>8.1}  built {:>16}  {}\n",
                gib(c.bytes),
                age,
                c.target.display()
            )),
            Err(k) => out.push_str(&format!(
                "keep    {:>8.1}  built {:>16}  {}  ({})\n",
                gib(c.bytes),
                age,
                c.target.display(),
                k.reason()
            )),
        }
    }
    let n = report.to_delete().count();
    out.push_str(&format!(
        "{} to delete ({:.1} GiB), {} kept ({:.1} GiB)\n",
        n,
        gib(report.delete_bytes()),
        report.candidates.len() - n,
        gib(report.keep_bytes())
    ));
    out
}

/// Newest mtime among the bookkeeping cargo rewrites on every build, per
/// profile: `deps/` and `.fingerprint/` gain entries, `.cargo-lock` and
/// `.rustc_info.json` are rewritten. None when none exists.
fn last_build(target: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    let mut touch = |p: PathBuf| {
        if let Ok(meta) = std::fs::metadata(&p) {
            if let Ok(m) = meta.modified() {
                newest = Some(newest.map_or(m, |n: SystemTime| n.max(m)));
            }
        }
    };
    touch(target.join(".rustc_info.json"));
    let profiles = std::fs::read_dir(target)
        .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
        .unwrap_or_default();
    for profile in profiles {
        if !profile.is_dir() {
            continue;
        }
        touch(profile.join(".cargo-lock"));
        for sub in ["deps", ".fingerprint", "build", "incremental"] {
            touch(profile.join(sub));
        }
    }
    newest
}

/// No build markers at all reads as recent: the scan cannot prove the
/// target is idle, so it keeps it (rule 2's "unknown reads as active").
fn recent(last_build: Option<SystemTime>, now: SystemTime, idle: Duration) -> bool {
    match last_build {
        Some(t) => now.duration_since(t).map(|age| age < idle).unwrap_or(true),
        None => true,
    }
}

/// Sum of file lengths under `dir`, symlinks not followed; unreadable
/// subtrees count as 0.
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_dir() {
                    stack.push(e.path());
                } else if ft.is_file() {
                    total += e.metadata().map(|m| m.len()).unwrap_or(0);
                }
            }
        }
    }
    total
}

/// Live process signals on this machine: every `/proc/<pid>/cwd` and
/// `/proc/<pid>/exe` link (a replaced executable reads "<path> (deleted)",
/// the marker is dropped). Empty where /proc is not linux's.
pub fn proc_signals() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut cwds = Vec::new();
    let mut exes = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return (cwds, exes);
    };
    for e in rd.flatten() {
        if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if !e
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            continue;
        }
        if let Ok(p) = std::fs::read_link(e.path().join("cwd")) {
            cwds.push(p);
        }
        if let Ok(p) = std::fs::read_link(e.path().join("exe")) {
            let link = p.to_string_lossy();
            let live = link.strip_suffix(" (deleted)").unwrap_or(&link);
            exes.push(PathBuf::from(live));
        }
    }
    (cwds, exes)
}

fn under_any(ws: &Path, paths: &[PathBuf]) -> bool {
    paths.iter().any(|p| p.starts_with(ws))
}

fn age_hours(t: SystemTime, now: SystemTime) -> f64 {
    now.duration_since(t)
        .map(|d| d.as_secs_f64() / 3600.0)
        .unwrap_or(0.0)
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-targets-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    /// A workspace with a target whose build markers carry `age`
    /// (`size_mib` MiB of payload in deps/).
    fn workspace(root: &Path, name: &str, age: Option<Duration>, size_mib: u64) -> PathBuf {
        let ws = root.join(name);
        touch(&ws.join("Cargo.toml"));
        touch(&ws.join("target/debug/deps/libfoo.rlib"));
        touch(&ws.join("target/debug/.cargo-lock"));
        std::fs::write(
            ws.join("target/debug/deps/blob"),
            vec![0u8; (size_mib * 1024 * 1024) as usize],
        )
        .unwrap();
        if let Some(age) = age {
            set_mtime(&ws.join("target/debug/deps"), SystemTime::now() - age);
            set_mtime(
                &ws.join("target/debug/.cargo-lock"),
                SystemTime::now() - age,
            );
        }
        ws
    }

    /// mtime by way of `touch -d @<epoch>`: a directory fd cannot be
    /// opened for writing, and the markers include directories.
    fn set_mtime(path: &Path, t: SystemTime) {
        let secs = t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        let out = std::process::Command::new("touch")
            .arg("-d")
            .arg(format!("@{secs}"))
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success(), "touch {} failed", path.display());
    }

    #[test]
    fn only_cargo_targets_are_candidates_and_idle_ones_delete() {
        let root = scratch("scan");
        let idle_ws = workspace(&root, "idle-repo", Some(Duration::from_secs(48 * 3600)), 2);
        let fresh_ws = workspace(&root, "fresh-repo", Some(Duration::from_secs(3600)), 3);
        // A dir without a Cargo.toml is not ours, target or not.
        touch(&root.join("notes/target/debug/x"));
        // A cargo workspace without a target: nothing to do.
        touch(&root.join("empty-repo/Cargo.toml"));
        let opts = Opts {
            idle: Duration::from_secs(24 * 3600),
            min_bytes: 1024 * 1024,
            ..Opts::new(&root)
        };
        let r = scan_with(&opts, SystemTime::now(), &[], &[]).unwrap();
        let by_ws = |ws: &Path| {
            r.candidates
                .iter()
                .find(|c| c.workspace == ws)
                .unwrap_or_else(|| panic!("{} not listed", ws.display()))
        };
        assert!(
            by_ws(&idle_ws).decision.is_ok(),
            "idle + no process: delete"
        );
        assert_eq!(by_ws(&fresh_ws).decision, Err(Keep::RecentBuild));
        assert!(
            !r.candidates.iter().any(|c| c.workspace.ends_with("notes")),
            "non-cargo dirs are never candidates"
        );
        assert!(!r
            .candidates
            .iter()
            .any(|c| c.workspace.ends_with("empty-repo")));
        // Sizes are real (payload + markers), in biggest-first order.
        assert!(by_ws(&idle_ws).bytes >= 2 * 1024 * 1024);
        assert_eq!(r.candidates[0].workspace, fresh_ws);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn live_processes_and_protected_checkouts_keep_their_targets() {
        let root = scratch("keep");
        let a = workspace(&root, "seat-a", Some(Duration::from_secs(48 * 3600)), 0);
        let b = workspace(&root, "seat-b", Some(Duration::from_secs(48 * 3600)), 0);
        let c = workspace(&root, "flagship", Some(Duration::from_secs(48 * 3600)), 0);
        let opts = Opts {
            idle: Duration::from_secs(24 * 3600),
            min_bytes: 0,
            never: vec![c.clone()],
            ..Opts::new(&root)
        };
        // seat-a: an agent with its cwd there; seat-b: nothing with its cwd
        // there, but a serve started from its target/release runs.
        let r = scan_with(
            &opts,
            SystemTime::now(),
            &[a.join("crates/core/src")],
            &[b.join("target/release/fleetd")],
        )
        .unwrap();
        let reason = |ws: &Path| {
            r.candidates
                .iter()
                .find(|x| x.workspace == ws)
                .unwrap()
                .decision
                .clone()
        };
        assert_eq!(reason(&a), Err(Keep::LiveProcess));
        assert_eq!(reason(&b), Err(Keep::LiveProcess));
        assert_eq!(reason(&c), Err(Keep::Protected));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_build_markers_and_small_targets_are_kept() {
        let root = scratch("markers");
        let ws = workspace(&root, "bare", None, 0);
        let mut opts = Opts {
            idle: Duration::from_secs(24 * 3600),
            min_bytes: 1024 * 1024,
            ..Opts::new(&root)
        };
        // Markers exist but carry no age -> their mtime is "now": recent.
        assert_eq!(
            scan_with(&opts, SystemTime::now(), &[], &[])
                .unwrap()
                .candidates[0]
                .decision,
            Err(Keep::RecentBuild)
        );
        // Markers older than the window, but a target below min_bytes.
        set_mtime(
            &ws.join("target/debug/deps"),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        );
        set_mtime(
            &ws.join("target/debug/.cargo-lock"),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        );
        opts.min_bytes = 1024 * 1024 * 1024;
        assert_eq!(
            scan_with(&opts, SystemTime::now(), &[], &[])
                .unwrap()
                .candidates[0]
                .decision,
            Err(Keep::Small)
        );
        // No marker at all: unknown reads as recent, never delete.
        std::fs::remove_dir_all(ws.join("target")).unwrap();
        std::fs::create_dir_all(ws.join("target/debug")).unwrap();
        touch(&ws.join("target/debug/orphan"));
        let r = scan_with(&opts, SystemTime::now(), &[], &[]).unwrap();
        assert_eq!(r.candidates[0].last_build, None);
        assert_eq!(r.candidates[0].decision, Err(Keep::RecentBuild));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_removes_only_the_delete_set_and_is_idempotent() {
        let root = scratch("apply");
        let del = workspace(&root, "idle-repo", Some(Duration::from_secs(48 * 3600)), 1);
        let keep = workspace(&root, "fresh-repo", Some(Duration::from_secs(3600)), 1);
        let opts = Opts {
            idle: Duration::from_secs(24 * 3600),
            min_bytes: 0,
            ..Opts::new(&root)
        };
        let r = scan_with(&opts, SystemTime::now(), &[], &[]).unwrap();
        let expected = r.delete_bytes();
        assert!(expected > 0);
        let (freed, failed) = apply(&r);
        assert_eq!(failed, Vec::<(PathBuf, String)>::new());
        assert_eq!(freed, expected);
        assert!(!del.join("target").exists(), "the idle target is gone");
        assert!(keep.join("target").is_dir(), "the fresh target stays");
        // Second scan: nothing left to delete, the report says so.
        let r2 = scan_with(&opts, SystemTime::now(), &[], &[]).unwrap();
        assert_eq!(r2.delete_bytes(), 0);
        let text = format_report(&r2);
        assert!(text.contains("0 to delete (0.0 GiB), 1 kept"), "{text}");
        assert!(
            text.contains("keep    ") && text.contains("(recent build)"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_signals_see_this_test_process() {
        let (cwds, exes) = proc_signals();
        // This very process: its cwd is the crate dir and its exe sits in
        // a target dir — whatever /proc says about us must be in the lists.
        let cwd = std::env::current_dir().unwrap();
        assert!(
            cwds.iter().any(|c| c == &cwd),
            "cwd {cwd:?} not in {cwds:?}"
        );
        let exe = std::env::current_exe().unwrap();
        assert!(
            exes.iter().any(|e| e == &exe),
            "exe {exe:?} not in {exes:?}"
        );
        // No "(deleted)" marker survives the scan.
        assert!(exes
            .iter()
            .all(|e| !e.to_string_lossy().ends_with(" (deleted)")));
    }
}
