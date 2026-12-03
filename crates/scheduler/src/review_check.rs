//! review_check: the automated checker behind the review gate (GATE-002,
//! 2026-12-02). GATE-001 made a seat's "done" land as `review` until a
//! checker passes it with evidence; this module IS a checker — the one that
//! runs the task's declared mechanical checks so a dispatch with a
//! `verify:` block needs no human between stop and done.
//!
//! What it will and will not do, by design:
//!
//! - Only a task that declares `verify: <shell command>` is auto-checkable.
//!   Without a declaration the dispatch is skipped every tick — a human or
//!   an LLM reviewer owes it. `user-verify` mode is skipped too: that
//!   verdict is the user's in person.
//! - Commands run in a scratch checkout of the head the seat DECLARED at
//!   finish (`head_at_finish`), never in the seat's working tree (it may
//!   have moved on or be dirty), with a scratch `FLEETD_DB` so a test run
//!   can never touch the production ledger. The checkout is a shared clone
//!   of the seat workspace made after the seat stopped; no seat hook runs.
//! - The head must be on the repo's default branch on the remote ("done =
//!   commit+push"): contained in the workspace's tracking ref, else verified
//!   by a real fetch. A fetch that cannot run leaves the dispatch in review
//!   (deferred, retried next tick) — never a pass, never a bounce.
//! - Red is a bounce (`review_fail`, the seat sees the failing command and
//!   the tail of its output); the checker's own failures (no checkout, no
//!   git, a spawn error) are deferred, not bounced: a broken checker must
//!   not read as broken work.
//! - Every pass writes the log path as evidence plus a `review_auto_passed`
//!   event naming the dispatch — who passed what stays auditable.
//!
//! Idempotent tick: `auto_tick` looks at the `review` rows and decides each
//! one; a dispatch leaves review through the existing pass/fail calls. The
//! CLI face is `fleetd review auto [<id>]`; the cadence is a fleetd job.

use anyhow::{Context, Result};
use fleetd_core::gate::{Acceptance, TaskSpec};
use fleetd_core::hostexec::{local_host, run_dur_in};
use rusqlite::Connection;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use store::ledger::{self, ReviewRow};

/// Event written when the checker passes a dispatch — the audit trail of
/// who passed (`review_pass` itself records only the evidence path).
pub const EVENT_PASSED: &str = "review_auto_passed";

/// The fleet-wide seat=workspace convention (`/home/cui/workspaces/<seat>`),
/// overridable for tests and scratch chains with `FLEETD_WORKSPACES`.
pub const DEFAULT_WORKSPACES: &str = "/home/cui/workspaces";
/// Per-command budget (`FLEETD_CHECK_CMD_SECS`).
pub const DEFAULT_CMD_SECS: u64 = 600;
/// Budget for all commands of one dispatch (`FLEETD_CHECK_TOTAL_SECS`).
pub const DEFAULT_TOTAL_SECS: u64 = 1800;
/// Most of one stream kept in the log; the rest is cut with a marker.
const LOG_HEAD_BYTES: usize = 64 * 1024;
/// The tail kept after the cut, so the error at the end survives.
const LOG_TAIL_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct Options {
    /// Root of the seat workspaces.
    pub workspaces: PathBuf,
    /// Where scratch checkouts go (`fleetd-check-<id>/`, removed after).
    pub scratch_root: PathBuf,
    /// Where the per-dispatch logs (the evidence) live.
    pub log_dir: PathBuf,
    pub per_command: Duration,
    pub total: Duration,
    /// Network fetch while verifying the push.
    pub network_push_check: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options::from_env()
    }
}

impl Options {
    /// `FLEETD_WORKSPACES`, `FLEETD_CHECK_SCRATCH` (scratch root),
    /// `FLEETD_CHECK_LOG_DIR`, `FLEETD_CHECK_CMD_SECS`,
    /// `FLEETD_CHECK_TOTAL_SECS`, `FLEETD_CHECK_OFFLINE=1` (no network).
    pub fn from_env() -> Options {
        let secs = |key: &str, default: u64| {
            std::env::var(key)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(default)
        };
        Options {
            workspaces: env_path("FLEETD_WORKSPACES")
                .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKSPACES)),
            scratch_root: env_path("FLEETD_CHECK_SCRATCH").unwrap_or_else(std::env::temp_dir),
            log_dir: env_path("FLEETD_CHECK_LOG_DIR")
                .unwrap_or_else(|| fleetd_core::paths::fleetd_home().join("checks")),
            per_command: Duration::from_secs(secs("FLEETD_CHECK_CMD_SECS", DEFAULT_CMD_SECS)),
            total: Duration::from_secs(secs("FLEETD_CHECK_TOTAL_SECS", DEFAULT_TOTAL_SECS)),
            network_push_check: std::env::var("FLEETD_CHECK_OFFLINE").is_err(),
        }
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Verify commands green, screenshots present: passed with the log as
    /// evidence.
    Passed,
    /// A declared check was red: bounced back to the seat.
    Failed,
    /// Not auto-checkable (no verify block, user-verify, no checkout): left
    /// exactly as it was.
    Skipped,
    /// The checker could not decide (push unverifiable, scratch clone
    /// failed, spawn error): left in review for the next tick.
    Deferred,
}

impl Verdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Passed => "passed",
            Verdict::Failed => "failed",
            Verdict::Skipped => "skipped",
            Verdict::Deferred => "deferred",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub id: i64,
    pub seat: String,
    pub verdict: Verdict,
    pub detail: String,
    /// The log (evidence on a pass); None when nothing was run.
    pub log: Option<PathBuf>,
}

/// One tick's result: `busy` = another checker holds the lock, nothing ran.
#[derive(Debug, Clone, Default)]
pub struct Tick {
    pub busy: bool,
    pub outcomes: Vec<Outcome>,
}

impl Tick {
    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let n = |v: Verdict| self.outcomes.iter().filter(|o| o.verdict == v).count();
        (
            n(Verdict::Passed),
            n(Verdict::Failed),
            n(Verdict::Skipped),
            n(Verdict::Deferred),
        )
    }
}

/// One idempotent pass over the review backlog. `only` narrows to one
/// dispatch id (the CLI's `review auto <id>`).
pub fn auto_tick(c: &Connection, only: Option<i64>, opts: &Options) -> Result<Tick> {
    let lock = match Lock::acquire(&opts.log_dir, opts.total + Duration::from_secs(300))? {
        Some(l) => l,
        None => {
            return Ok(Tick {
                busy: true,
                outcomes: Vec::new(),
            })
        }
    };
    let rows = ledger::review_list(c)?;
    let mut outcomes = Vec::new();
    for row in rows
        .iter()
        .filter(|r| r.state == "review")
        .filter(|r| only.is_none_or(|id| r.id == id))
    {
        let outcome = match check_one(c, row, opts) {
            Ok(o) => o,
            Err(e) => Outcome {
                id: row.id,
                seat: row.seat.clone(),
                verdict: Verdict::Deferred,
                detail: format!("checker error: {e:#}"),
                log: None,
            },
        };
        outcomes.push(outcome);
    }
    drop(lock);
    Ok(Tick {
        busy: false,
        outcomes,
    })
}

fn check_one(c: &Connection, row: &ReviewRow, opts: &Options) -> Result<Outcome> {
    let outcome = |verdict: Verdict, detail: String, log: Option<PathBuf>| Outcome {
        id: row.id,
        seat: row.seat.clone(),
        verdict,
        detail,
        log,
    };
    if row.acceptance.as_deref() == Some(Acceptance::UserVerify.as_str()) {
        return Ok(outcome(
            Verdict::Skipped,
            "user-verify: the user checks in person".into(),
            None,
        ));
    }
    let ws = opts.workspaces.join(&row.seat);
    let (text, source) = task_text(c, &ws, row);
    let Some(text) = text else {
        return Ok(outcome(
            Verdict::Skipped,
            format!("no task text behind the tag ({})", tag_head(&row.tag)),
            None,
        ));
    };
    let spec = TaskSpec::from_task_text(&text);
    if spec.verify.is_empty() {
        return Ok(outcome(
            Verdict::Skipped,
            "no verify: declaration — a human or LLM checker owes this review".into(),
            None,
        ));
    }
    // GATE-SPEC-SNAPSHOT-001: without a dispatch-time snapshot (baseline
    // blob unavailable) the verify block on disk may have been rewritten
    // after dispatch — its checks cannot be trusted to auto-pass. The row
    // stays exactly where it is and the reason says so.
    if source == "task file on disk" {
        return Ok(outcome(
            Verdict::Skipped,
            "task book has no dispatch-time snapshot — on-disk declarations \
             are untrusted; a human or LLM checker owes this review"
                .into(),
            None,
        ));
    }
    let Some(head) = row.head_at_finish.as_deref() else {
        return Ok(outcome(
            Verdict::Skipped,
            "no head recorded at finish".into(),
            None,
        ));
    };
    if !git(&ws, ["rev-parse", "--is-inside-work-tree"])
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return Ok(outcome(
            Verdict::Skipped,
            format!("no local checkout at {}", ws.display()),
            None,
        ));
    }
    // From here on the checker ran something: the log is the record.
    let log_path = opts.log_dir.join(format!("{}.log", row.id));
    let mut log = Log::open(&log_path)?;
    log.header(row, &ws, source);
    let full = match full_head(&ws, head) {
        Some(f) => f,
        None => {
            return Ok(fail(
                c,
                row,
                &mut log,
                &format!("head {head} is not a commit in {}", ws.display()),
            ))
        }
    };
    let scratch = opts.scratch_root.join(format!("fleetd-check-{}", row.id));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).with_context(|| format!("create {}", scratch.display()))?;
    // Removed on every exit path — pass, bounce or error.
    let _scratch = Scratch(scratch.clone());
    let repo = scratch.join("repo");
    log.section("scratch checkout");
    log.line(&format!(
        "git clone --shared {} -> {}",
        ws.display(),
        repo.display()
    ));
    let (ws_s, repo_s) = (ws.display().to_string(), repo.display().to_string());
    let cloned = git(
        Path::new("."),
        [
            "clone",
            "--quiet",
            "--shared",
            "--no-checkout",
            ws_s.as_str(),
            repo_s.as_str(),
        ],
    )
    .and_then(|o| ok_or(o, "clone"))
    .and_then(|_| {
        git(&repo, ["checkout", "--quiet", "--detach", full.as_str()])
            .and_then(|o| ok_or(o, "checkout"))
    });
    if let Err(e) = cloned {
        log.line(&format!("scratch checkout failed: {e:#}"));
        return Ok(outcome(
            Verdict::Deferred,
            format!("scratch checkout failed: {e:#}"),
            Some(log.path.clone()),
        ));
    }
    log.line(&format!("checked out {full}"));
    match push_state(&ws, &repo, &full, opts, &mut log) {
        Push::OnRemote => {}
        Push::Missing(branch) => {
            return Ok(fail(
                c,
                row,
                &mut log,
                &format!("head {head} is not on origin/{branch}: push before claiming done"),
            ))
        }
        Push::Unknown(why) => {
            log.line(&format!("push not verified: {why}"));
            return Ok(outcome(
                Verdict::Deferred,
                format!("push not verified: {why}"),
                Some(log.path.clone()),
            ));
        }
    }
    // The declared checks, in order, under one budget.
    let started = Instant::now();
    let repo_dir = repo.display().to_string();
    for cmd in &spec.verify {
        let Some(remaining) = opts.total.checked_sub(started.elapsed()) else {
            return Ok(fail(
                c,
                row,
                &mut log,
                &format!(
                    "total budget of {}s exhausted before `{cmd}`",
                    opts.total.as_secs()
                ),
            ));
        };
        let deadline = remaining.min(opts.per_command);
        log.section(&format!("$ {cmd}"));
        let line = format!(
            "export FLEETD_DB={} FLEETD_CHECK_DIR={}; \
             PATH=\"$HOME/.cargo/bin:$HOME/.local/bin:$PATH\"; export PATH; {cmd}",
            sh_quote(&scratch.join("ledger.db").display().to_string()),
            sh_quote(&scratch.display().to_string())
        );
        let out = match run_dur_in(&local_host(), &line, deadline, Some(&repo_dir)) {
            Ok(o) => o,
            Err(e) => {
                log.line(&format!("spawn failed: {e:#}"));
                return Ok(outcome(
                    Verdict::Deferred,
                    format!("could not run `{cmd}`: {e:#}"),
                    Some(log.path.clone()),
                ));
            }
        };
        log.stream("stdout", &out.stdout);
        log.stream("stderr", &out.stderr);
        log.line(&format!(
            "-> exit {} in {} ms (budget {}s)",
            out.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".into()),
            out.duration_ms,
            deadline.as_secs()
        ));
        if out.timed_out {
            return Ok(fail(
                c,
                row,
                &mut log,
                &format!("`{cmd}` timed out after {}s", deadline.as_secs()),
            ));
        }
        if out.exit_code != Some(0) {
            let tail: String = out
                .stderr
                .lines()
                .chain(out.stdout.lines())
                .rev()
                .take(5)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ");
            let tail: String = tail.chars().take(300).collect();
            return Ok(fail(
                c,
                row,
                &mut log,
                &format!(
                    "`{cmd}` exited {}{}",
                    out.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "none".into()),
                    if tail.is_empty() {
                        String::new()
                    } else {
                        format!(": {tail}")
                    }
                ),
            ));
        }
    }
    if !spec.screenshots.is_empty() {
        log.section("screenshots");
    }
    for shot in &spec.screenshots {
        let p = if Path::new(shot).is_absolute() {
            PathBuf::from(shot)
        } else {
            repo.join(shot)
        };
        let found = std::fs::metadata(&p)
            .ok()
            .filter(|m| m.is_file() && m.len() > 0)
            .and_then(|_| std::fs::read(&p).ok())
            .and_then(|bytes| image_kind(&bytes).map(|k| (k, bytes.len())));
        match found {
            Some((kind, len)) => {
                log.line(&format!(
                    "{shot}: {kind}, {len} bytes (presence only; content not judged)"
                ));
            }
            None => {
                return Ok(fail(
                    c,
                    row,
                    &mut log,
                    &format!("screenshot {shot} is missing, empty or not an image"),
                ))
            }
        }
    }
    // GATE-EVIDENCE-001: the log IS the evidence for an auto-pass — if its
    // writes silently failed, the recorded path points at a hollow file
    // and the pass must bounce instead of landing done.
    if let Some(err) = log.write_error.clone() {
        return Ok(fail(
            c,
            row,
            &mut log,
            &format!("evidence log write failed: {err}"),
        ));
    }
    let evidence = log.path.display().to_string();
    ledger::review_pass(c, row.id, &evidence)?;
    let note = format!(
        "dispatch {} passed by the auto checker: {} verify command(s) green, {} screenshot(s) present; evidence {evidence}",
        row.id,
        spec.verify.len(),
        spec.screenshots.len()
    );
    ledger::record_event(c, &row.seat, EVENT_PASSED, Some(head), Some(&note))?;
    log.section("PASSED");
    log.line(&note);
    Ok(outcome(
        Verdict::Passed,
        format!(
            "{} verify command(s) green, {} screenshot(s) present",
            spec.verify.len(),
            spec.screenshots.len()
        ),
        Some(log.path.clone()),
    ))
}

/// `Ok(output)` unless git failed, with stderr as the error.
fn ok_or(out: Output, what: &str) -> Result<()> {
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    anyhow::bail!(
        "git {what} failed: {}",
        if err.is_empty() {
            format!("exit {:?}", out.status.code())
        } else {
            err
        }
    )
}

/// Single-quote a path for the `sh -c` command line.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn image_kind(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpeg");
    }
    if bytes.starts_with(b"GIF8") {
        return Some("gif");
    }
    if bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("webp");
    }
    None
}

enum Push {
    /// The head is on the remote's default branch.
    OnRemote,
    /// Verified absent from that branch.
    Missing(String),
    /// Could not be verified either way (no tracking ref, fetch failed).
    Unknown(String),
}

/// "Done = commit+push": the head must be on the default branch of the
/// workspace's origin. Offline first — the workspace's tracking ref only
/// ever moves toward the remote, so containing the head means the remote
/// had it. Otherwise a real fetch into the scratch clone (never into the
/// seat's repo) decides; a fetch that cannot run is Unknown, not Missing.
fn push_state(ws: &Path, repo: &Path, full: &str, opts: &Options, log: &mut Log) -> Push {
    log.section("push check");
    let Some(branch) = default_branch(ws) else {
        return Push::Unknown(format!("no origin/HEAD in {}", ws.display()));
    };
    let tracking = format!("refs/remotes/origin/{branch}");
    let out = match git(ws, ["merge-base", "--is-ancestor", full, &tracking]) {
        Ok(o) => o,
        Err(e) => return Push::Unknown(format!("merge-base: {e:#}")),
    };
    match out.status.code() {
        Some(0) => {
            log.line(&format!(
                "head is contained in {tracking} (workspace tracking ref)"
            ));
            return Push::OnRemote;
        }
        Some(1) => {}
        _ => {
            return Push::Unknown(format!(
                "merge-base against {tracking}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
    log.line(&format!("head not in {tracking}; asking the remote"));
    if !opts.network_push_check {
        return Push::Unknown(format!(
            "offline mode: {tracking} does not contain the head"
        ));
    }
    let url = match git(ws, ["remote", "get-url", "origin"]) {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        Ok(o) => {
            return Push::Unknown(format!(
                "origin url: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ))
        }
        Err(e) => return Push::Unknown(format!("origin url: {e:#}")),
    };
    if let Err(e) = git(repo, ["remote", "set-url", "origin", &url]) {
        return Push::Unknown(format!("set-url: {e:#}"));
    }
    let fetch = format!(
        "GIT_TERMINAL_PROMPT=0 git -C {} fetch --quiet origin {}",
        sh_quote(&repo.display().to_string()),
        sh_quote(&branch)
    );
    let fetched = match run_dur_in(&local_host(), &fetch, Duration::from_secs(180), None) {
        Ok(o) => o,
        Err(e) => return Push::Unknown(format!("fetch origin {branch}: {e:#}")),
    };
    if fetched.timed_out {
        return Push::Unknown(format!("fetch origin {branch}: timed out"));
    }
    if !fetched.ok() {
        return Push::Unknown(format!(
            "fetch origin {branch}: {}",
            String::from_utf8_lossy(&fetched.stderr_raw).trim()
        ));
    }
    match git(repo, ["merge-base", "--is-ancestor", full, "FETCH_HEAD"]) {
        Ok(o) if o.status.code() == Some(0) => {
            log.line(&format!("head is on origin/{branch} (fetched)"));
            Push::OnRemote
        }
        Ok(o) if o.status.code() == Some(1) => {
            log.line(&format!(
                "origin/{branch} (fetched) does not contain the head"
            ));
            Push::Missing(branch)
        }
        Ok(o) => Push::Unknown(format!(
            "merge-base against FETCH_HEAD: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Push::Unknown(format!("merge-base against FETCH_HEAD: {e:#}")),
    }
}

/// The default branch of the workspace's origin (`origin/HEAD`, else
/// `main`/`master` when such a tracking ref exists). Only plain branch
/// names pass — the name is interpolated into a shell command line.
fn default_branch(ws: &Path) -> Option<String> {
    let from_head = git(
        ws,
        [
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    .and_then(|s| s.strip_prefix("origin/").map(str::to_string));
    let candidates = from_head
        .into_iter()
        .chain(["main", "master"].into_iter().map(String::from));
    for b in candidates {
        let plain = !b.is_empty()
            && b.len() <= 200
            && b.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c));
        let known = git(
            ws,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/remotes/origin/{b}"),
            ],
        )
        .map(|o| o.status.success())
        .unwrap_or(false);
        if plain && known {
            return Some(b);
        }
    }
    None
}

/// Bounce the dispatch with the checker's reason; the log is kept.
fn fail(c: &Connection, row: &ReviewRow, log: &mut Log, why: &str) -> Outcome {
    log.line(&format!("FAILED: {why}"));
    let reason = format!("auto-check: {why} (log {})", log.path.display());
    if let Err(e) = ledger::review_fail(c, row.id, &reason) {
        log.line(&format!("review_fail error: {e:#}"));
    }
    Outcome {
        id: row.id,
        seat: row.seat.clone(),
        verdict: Verdict::Failed,
        detail: why.to_string(),
        log: Some(log.path.clone()),
    }
}

fn tag_head(tag: &str) -> String {
    tag.lines().next().unwrap_or("").chars().take(60).collect()
}

fn full_head(ws: &Path, head: &str) -> Option<String> {
    if !is_hex(head, 4) {
        return None;
    }
    let spec = format!("{head}^{{commit}}");
    let out = git(ws, ["rev-parse", "--verify", "--quiet", spec.as_str()]).ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn is_hex(s: &str, min: usize) -> bool {
    s.len() >= min && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `git <args>` in `dir`, no shell: every argument is passed as itself
/// (heads and branch names come from the ledger, never through `sh -c`).
fn git<S: AsRef<std::ffi::OsStr>, const N: usize>(dir: &Path, args: [S; N]) -> Result<Output> {
    let shown: Vec<String> = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().to_string())
        .collect();
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("spawn git {}", shown.join(" ")))
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Log {
    path: PathBuf,
    file: std::fs::File,
    /// GATE-EVIDENCE-001: first write failure, if any. A log that could
    /// not actually be written is not evidence — the checker must refuse
    /// to auto-pass on it instead of recording a hollow file.
    write_error: Option<String>,
}

impl Log {
    fn open(path: &Path) -> Result<Log> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        Ok(Log {
            path: path.to_path_buf(),
            file,
            write_error: None,
        })
    }

    fn header(&mut self, row: &ReviewRow, ws: &Path, source: &str) {
        let at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        self.line(&format!(
            "=== review auto — dispatch {} (seat {}) at {at} ===",
            row.id, row.seat
        ));
        self.line(&format!("task text: {source}; workspace {}", ws.display()));
        self.line(&format!(
            "baseline {} -> head {}",
            row.baseline_head.as_deref().unwrap_or("-"),
            row.head_at_finish.as_deref().unwrap_or("-")
        ));
    }

    fn line(&mut self, s: &str) {
        if let Err(e) = writeln!(self.file, "{s}") {
            // Keep the first failure; later lines likely fail the same way
            // and the detail of the first one is the diagnosis.
            self.write_error.get_or_insert(e.to_string());
        }
    }

    /// A section heading for one step.
    fn section(&mut self, s: &str) {
        self.line("");
        self.line(&format!("--- {s} ---"));
    }

    /// Command output, cut to a head and a tail when huge.
    fn stream(&mut self, name: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        self.line(&format!("[{name}]"));
        let len = text.len();
        if len <= LOG_HEAD_BYTES + LOG_TAIL_BYTES {
            self.line(text.trim_end());
            return;
        }
        let (head, rest) = text.split_at(char_boundary(text, LOG_HEAD_BYTES));
        let tail = &rest[char_boundary(rest, rest.len() - LOG_TAIL_BYTES)..];
        self.line(head.trim_end());
        self.line(&format!(
            "[... {} bytes cut ...]",
            len - LOG_HEAD_BYTES - LOG_TAIL_BYTES
        ));
        self.line(tail.trim_end());
    }
}

/// Largest byte index `<= at` on a char boundary.
fn char_boundary(text: &str, at: usize) -> usize {
    let mut i = at.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The task text behind a dispatch: the tag itself when inline; for a task
/// file, the file AS IT WAS at the dispatch baseline when it is tracked in
/// the seat workspace (a seat editing the task book after the fact cannot
/// rewrite its own verify block), else the file on disk.
fn task_text(c: &Connection, ws: &Path, row: &ReviewRow) -> (Option<String>, &'static str) {
    if ledger::tag_is_inline(&row.tag) {
        return (Some(row.tag.clone()), "inline tag");
    }
    // GATE-QUEUE-E2E-001: a queue brief is its own dispatch-time snapshot —
    // task_brief is written once at submit and the flow never edits it, so
    // the checker trusts it over any on-disk file (a queue path lives
    // outside the workspace and can never resolve at a git baseline).
    if let Some(job) = store::queue::id_from_gate_tag(&row.tag) {
        if let Ok(qrow) = store::queue::get_row(c, &job) {
            let body = store::queue::task_body(&qrow);
            if !body.trim().is_empty() {
                return (Some(body), "queue brief (submitted)");
            }
        }
    }
    if let (Some(base), Some(rel)) = (row.baseline_head.as_deref(), file_tag_rel(&row.tag, ws)) {
        if is_hex(base, 4) {
            let blob = format!("{base}:{rel}");
            if let Ok(out) = git(ws, ["show", blob.as_str()]) {
                if out.status.success() {
                    if let Ok(text) = String::from_utf8(out.stdout) {
                        return (Some(text), "task file at baseline");
                    }
                }
            }
        }
    }
    (ledger::task_text_for_tag(&row.tag), "task file on disk")
}

/// A file tag made relative to the workspace, when it lives under it.
fn file_tag_rel(tag: &str, ws: &Path) -> Option<String> {
    let p = Path::new(tag.trim());
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        ws.join(p)
    };
    let rel = p.strip_prefix(ws).ok()?;
    Some(rel.to_string_lossy().to_string())
}

/// Cross-tick lock: two checkers must never judge the same dispatch at
/// once. `create_new` is the atomic claim; a file older than `stale_after`
/// is a dead checker's and is taken over.
struct Lock(PathBuf);

impl Lock {
    fn acquire(dir: &Path, stale_after: Duration) -> Result<Option<Lock>> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join(".lock");
        let claim = || -> Result<bool> {
            match std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{} {}", std::process::id(), now_secs());
                    Ok(true)
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(e) => Err(e).with_context(|| format!("open {}", path.display())),
            }
        };
        if claim()? {
            return Ok(Some(Lock(path)));
        }
        // The claim records when it was taken; a file older than any tick
        // could still be running is a dead checker's.
        let claimed_at = std::fs::read_to_string(&path).ok().and_then(|t| {
            t.split_whitespace()
                .nth(1)
                .and_then(|t| t.parse::<u64>().ok())
        });
        let age = claimed_at
            .map(|t| now_secs().saturating_sub(t))
            .unwrap_or(u64::MAX);
        if Duration::from_secs(age) < stale_after {
            return Ok(None);
        }
        let _ = std::fs::remove_file(&path);
        Ok(claim()?.then_some(Lock(path)))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_signatures_and_quotes() {
        assert_eq!(
            image_kind(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0]),
            Some("png")
        );
        assert_eq!(image_kind(&[0xff, 0xd8, 0xff, 0xe0]), Some("jpeg"));
        assert_eq!(image_kind(b"GIF89a"), Some("gif"));
        assert_eq!(image_kind(b"BM"), Some("bmp"));
        assert_eq!(image_kind(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(image_kind(b"RIFF\0\0\0\0AVI "), None);
        assert_eq!(image_kind(b""), None);
        assert_eq!(sh_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(char_boundary("héllo", 2), 1);
        assert_eq!(char_boundary("héllo", 99), 6);
    }

    #[test]
    fn log_stream_cuts_huge_output_on_char_boundaries() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-check-log-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let mut log = Log::open(&dir.join("x.log")).unwrap();
        let text: String = "é".repeat(LOG_HEAD_BYTES / 2 + LOG_TAIL_BYTES / 2 + 50);
        log.stream("stdout", &text);
        log.line("after");
        let body = std::fs::read_to_string(dir.join("x.log")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(body.contains("bytes cut"), "{body:.200}");
        assert!(body.ends_with("after\n"));
        assert!(body.starts_with("[stdout]\né"));
    }

    #[test]
    fn log_write_failure_is_recorded_not_swallowed() {
        // GATE-EVIDENCE-001: a log that cannot actually be written is not
        // evidence — the failure must surface (the check_one gate refuses
        // to auto-pass on it) instead of `let _ =` swallowing it.
        let dir = std::env::temp_dir().join(format!(
            "fleetd-check-logfail-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let mut log = Log::open(&dir.join("x.log")).unwrap();
        assert!(log.write_error.is_none());
        log.line("writes fine");
        assert!(log.write_error.is_none());
        // Swap in a read-only handle: every subsequent write fails (EBADF).
        log.file = std::fs::File::open(&log.path).unwrap();
        log.line("this one fails");
        log.line("so does this");
        let err = log.write_error.expect("the first failure is kept");
        assert!(!err.is_empty(), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_admits_one_checker_and_takes_over_a_stale_one() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-check-lock-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let held = Lock::acquire(&dir, Duration::from_secs(3600)).unwrap();
        assert!(held.is_some());
        assert!(Lock::acquire(&dir, Duration::from_secs(3600))
            .unwrap()
            .is_none());
        drop(held);
        assert!(Lock::acquire(&dir, Duration::from_secs(3600))
            .unwrap()
            .is_some());
        // A claim older than any tick could run is a dead checker's.
        std::fs::write(
            dir.join(".lock"),
            format!("1 {}", now_secs().saturating_sub(7200)),
        )
        .unwrap();
        assert!(Lock::acquire(&dir, Duration::from_secs(3600))
            .unwrap()
            .is_some());
        // Garbage in the lock file reads as stale too (never a wedged gate).
        std::fs::write(dir.join(".lock"), "garbage").unwrap();
        assert!(Lock::acquire(&dir, Duration::from_secs(3600))
            .unwrap()
            .is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chain tests run real git and real `sh`: unix only.
    #[cfg(unix)]
    mod chain {
        use super::*;
        use fleetd_core::verdict::SeatEvent;
        use std::path::{Path, PathBuf};

        const SEAT: &str = "kode-seat";
        const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
        const GREEN_TASK: &str = "fix the greeting\nacceptance: adversarial\n\
             verify: test \"$(cat greeting.txt)\" = hi\n\
             verify: test -f README.md\n\
             screenshot: shot.png\n";
        const PLAIN_TASK: &str = "plain\nacceptance: adversarial\nverify: test -f x.txt\n";

        /// A seat workspace cloned from a bare origin, plus an in-memory
        /// ledger.
        struct Fixture {
            root: PathBuf,
            ws: PathBuf,
            c: Connection,
            baseline: String,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        /// `git <args>` over a slice (the production helper takes arrays).
        fn gitv(dir: &Path, args: &[&str]) -> Result<Output> {
            Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(Into::into)
        }

        fn git_ok(dir: &Path, args: &[&str]) -> Output {
            let o = gitv(dir, args).expect("git runs");
            assert!(
                o.status.success(),
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&o.stderr)
            );
            o
        }

        fn short_head(ws: &Path) -> String {
            String::from_utf8_lossy(&git_ok(ws, &["rev-parse", "--short", "HEAD"]).stdout)
                .trim()
                .to_string()
        }

        impl Fixture {
            fn new(tag: &str) -> Fixture {
                let root = std::env::temp_dir().join(format!(
                    "fleetd-check-{tag}-{}-{}",
                    std::process::id(),
                    now_secs()
                ));
                let (origin, ws) = (root.join("origin.git"), root.join("workspaces").join(SEAT));
                std::fs::create_dir_all(&root).unwrap();
                let origin = origin.to_str().unwrap().to_string();
                let ws_s = ws.to_str().unwrap().to_string();
                git_ok(&root, &["init", "--quiet", "--bare", "-b", "main", &origin]);
                git_ok(&root, &["init", "--quiet", "-b", "main", &ws_s]);
                git_in(&ws, &["config", "user.email", "t@t"]);
                git_in(&ws, &["config", "user.name", "t"]);
                std::fs::write(ws.join("README.md"), "hello\n").unwrap();
                git_ok(&ws, &["add", "README.md"]);
                git_ok(
                    &ws,
                    &[
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--quiet",
                        "-m",
                        "init",
                    ],
                );
                git_ok(&ws, &["remote", "add", "origin", &origin]);
                git_ok(&ws, &["push", "--quiet", "-u", "origin", "main"]);
                let c = Connection::open_in_memory().unwrap();
                store::ledger::migrate(&c).unwrap();
                let baseline = short_head(&ws);
                Fixture {
                    root,
                    ws,
                    c,
                    baseline,
                }
            }

            fn opts(&self) -> Options {
                Options {
                    workspaces: self.root.join("workspaces"),
                    scratch_root: self.root.join("scratch"),
                    log_dir: self.root.join("logs"),
                    per_command: Duration::from_secs(60),
                    total: Duration::from_secs(120),
                    network_push_check: true,
                }
            }

            /// Commit files in the seat workspace; returns the short head.
            fn commit(&self, files: &[(&str, &[u8])]) -> String {
                for (name, body) in files {
                    let path = self.ws.join(name);
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir).unwrap();
                    }
                    std::fs::write(path, body).unwrap();
                }
                let mut add = vec!["add"];
                add.extend(files.iter().map(|(n, _)| *n));
                git_in(&self.ws, &add);
                git_ok(
                    &self.ws,
                    &[
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "--quiet",
                        "-m",
                        "work",
                    ],
                );
                short_head(&self.ws)
            }

            fn push(&self) {
                git_ok(&self.ws, &["push", "--quiet", "origin", "main"]);
            }

            /// The dispatch leg: recorded with the workspace head as baseline.
            fn dispatch(&self, task: &str) -> i64 {
                ledger::record_dispatch(&self.c, SEAT, task, Some(&self.baseline)).unwrap();
                self.c.last_insert_rowid()
            }

            /// The seat leg: a Stop-hook event carrying the head and dirty count.
            fn stop(&self, head: &str, dirty: i64) {
                let ev = SeatEvent {
                    seat: SEAT.into(),
                    head: Some(head.into()),
                    open: Some(0),
                    blocked: None,
                    dirty: Some(dirty),
                    kind: "stop".into(),
                    attempt: None,
                };
                ledger::ingest(&self.c, &ev).unwrap();
            }

            fn row(&self, id: i64) -> (String, Option<String>, i64, Option<String>) {
                self.c
                    .query_row(
                        "SELECT state, evidence_path, reject_count, review_note FROM dispatches WHERE id=?1",
                        rusqlite::params![id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .unwrap()
            }

            fn events(&self, kind: &str) -> Vec<String> {
                let mut st = self
                    .c
                    .prepare("SELECT note FROM events WHERE kind=?1 ORDER BY id")
                    .unwrap();
                st.query_map(rusqlite::params![kind], |r| r.get::<_, Option<String>>(0))
                    .unwrap()
                    .map(|r| r.unwrap().unwrap_or_default())
                    .collect()
            }

            /// The whole chain for one task: dispatch → seat commits and
            /// stops → one checker tick over the backlog.
            fn run(&self, task: &str, files: &[(&str, &[u8])], push: bool) -> (i64, Outcome) {
                let id = self.dispatch(task);
                let head = self.commit(files);
                if push {
                    self.push();
                }
                self.stop(&head, 0);
                assert_eq!(self.row(id).0, "review", "the seat leg must land in review");
                let mut tick = auto_tick(&self.c, Some(id), &self.opts()).unwrap();
                assert!(!tick.busy);
                assert_eq!(tick.outcomes.len(), 1);
                (id, tick.outcomes.pop().unwrap())
            }
        }

        fn git_in(dir: &Path, args: &[&str]) -> Output {
            gitv(dir, args).expect("git runs")
        }

        #[test]
        fn green_chain_passes_end_to_end() {
            let f = Fixture::new("green");
            let (id, o) = f.run(
                GREEN_TASK,
                &[("greeting.txt", b"hi\n"), ("shot.png", PNG)],
                true,
            );
            assert_eq!(o.verdict, Verdict::Passed, "{}", o.detail);
            assert!(o
                .detail
                .contains("2 verify command(s) green, 1 screenshot(s) present"));
            let (state, evidence, rejects, _) = f.row(id);
            assert_eq!((state.as_str(), rejects), ("done", 0));
            let evidence = evidence.expect("evidence path recorded");
            assert_eq!(
                Path::new(&evidence),
                f.root
                    .join("logs")
                    .join(format!("{id}.log"))
                    .to_str()
                    .unwrap()
            );
            let log = std::fs::read_to_string(&evidence).unwrap();
            assert!(log.contains("$ test \"$(cat greeting.txt)\" = hi"), "{log}");
            assert!(log.contains("exit 0 in"), "{log}");
            assert!(log.contains("shot.png: png,"), "{log}");
            assert!(
                log.contains("head is contained in refs/remotes/origin/main"),
                "{log}"
            );
            assert!(log.contains("PASSED"), "{log}");
            let notes = f.events(EVENT_PASSED);
            assert_eq!(notes.len(), 1);
            assert!(notes[0].contains(&format!("dispatch {id} passed by the auto checker")));
            // The scratch checkout is gone; a second tick has nothing to do.
            assert!(!f
                .root
                .join("scratch")
                .join(format!("fleetd-check-{id}"))
                .exists());
            assert!(auto_tick(&f.c, None, &f.opts())
                .unwrap()
                .outcomes
                .is_empty());
        }

        #[test]
        fn on_disk_book_without_snapshot_is_never_auto_passed() {
            // GATE-SPEC-SNAPSHOT-001: a file book outside the dispatch
            // baseline (no blob at the recorded head) carries no trusted
            // verify block — the checker skips with an explicit reason
            // instead of running possibly rewritten declarations, and the
            // row stays in review.
            let f = Fixture::new("nosnap");
            let books = f.root.join("books"); // outside the seat workspace
            std::fs::create_dir_all(&books).unwrap();
            let path = books.join("task.md");
            std::fs::write(
                &path,
                "build it\nacceptance: adversarial\nverify: test -f x.txt\n",
            )
            .unwrap();
            ledger::record_dispatch(&f.c, SEAT, path.to_str().unwrap(), Some(&f.baseline))
                .unwrap();
            let id = f.c.last_insert_rowid();
            let head = f.commit(&[("x.txt", b"x\n")]);
            f.stop(&head, 0);
            assert_eq!(f.row(id).0, "review", "the seat leg must land in review");
            let mut tick = auto_tick(&f.c, Some(id), &f.opts()).unwrap();
            assert!(!tick.busy);
            assert_eq!(tick.outcomes.len(), 1);
            let o = tick.outcomes.pop().unwrap();
            assert_eq!(o.verdict, Verdict::Skipped, "{}", o.detail);
            assert!(
                o.detail.contains("no dispatch-time snapshot"),
                "{}",
                o.detail
            );
            let (state, _, _, _) = f.row(id);
            assert_eq!(state, "review", "the untrusted row stays in review");
        }

        #[test]
        fn red_verify_bounces_with_the_failing_command() {
            let f = Fixture::new("red");
            let task = "add the file\nacceptance: adversarial\nverify: test -f missing.txt\n";
            let (id, o) = f.run(task, &[("other.txt", b"x\n")], true);
            assert_eq!(o.verdict, Verdict::Failed);
            assert!(
                o.detail.contains("`test -f missing.txt` exited 1"),
                "{}",
                o.detail
            );
            let (state, _, rejects, note) = f.row(id);
            assert_eq!((state.as_str(), rejects), ("review_failed", 1));
            let note = note.unwrap();
            assert!(
                note.starts_with("auto-check: `test -f missing.txt` exited 1"),
                "{note}"
            );
            assert_eq!(f.events("review_rejected").len(), 1);
            assert!(f.events(EVENT_PASSED).is_empty());
            // review_failed is not the checker's business any more.
            assert!(auto_tick(&f.c, None, &f.opts())
                .unwrap()
                .outcomes
                .is_empty());
        }

        #[test]
        fn slow_command_is_a_timeout_not_a_hang() {
            let f = Fixture::new("slow");
            let mut opts = f.opts();
            opts.per_command = Duration::from_secs(1);
            let id = f.dispatch("slow\nacceptance: adversarial\nverify: sleep 30\n");
            let head = f.commit(&[("x.txt", b"x\n")]);
            f.push();
            f.stop(&head, 0);
            let started = Instant::now();
            let tick = auto_tick(&f.c, Some(id), &opts).unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the deadline must cut the command"
            );
            assert_eq!(tick.outcomes[0].verdict, Verdict::Failed);
            assert!(
                tick.outcomes[0].detail.contains("timed out after 1s"),
                "{}",
                tick.outcomes[0].detail
            );
        }

        #[test]
        fn without_a_verify_block_the_dispatch_is_left_for_a_reviewer() {
            let f = Fixture::new("noverify");
            let (id, o) = f.run(
                "just do it\nacceptance: adversarial\n",
                &[("x.txt", b"x\n")],
                true,
            );
            assert_eq!(o.verdict, Verdict::Skipped);
            assert!(o.detail.contains("no verify: declaration"));
            assert!(o.log.is_none(), "nothing ran, nothing logged");
            assert_eq!(f.row(id).0, "review");
            // Screenshots alone are presence, not a judgement.
            let (id2, o2) = f.run(
                "ui polish\nacceptance: adversarial\nscreenshot: a.png",
                &[("y.txt", b"y\n")],
                true,
            );
            assert_eq!(o2.verdict, Verdict::Skipped);
            assert_eq!(f.row(id2).0, "review");
        }

        #[test]
        fn user_verify_is_never_passed_by_the_script() {
            let f = Fixture::new("uv");
            let (id, o) = f.run(
                "ship it\nacceptance: user-verify\nverify: true\n",
                &[("x.txt", b"x\n")],
                true,
            );
            assert_eq!(o.verdict, Verdict::Skipped);
            assert!(o.detail.starts_with("user-verify"));
            assert_eq!(f.row(id).0, "review");
        }

        #[test]
        fn unpushed_head_bounces_only_after_asking_the_remote() {
            let f = Fixture::new("unpushed");
            let (id, o) = f.run(PLAIN_TASK, &[("x.txt", b"x\n")], false);
            assert_eq!(o.verdict, Verdict::Failed);
            assert!(o.detail.contains("is not on origin/main"), "{}", o.detail);
            assert_eq!(f.row(id).0, "review_failed");
            let log = std::fs::read_to_string(o.log.unwrap()).unwrap();
            assert!(log.contains("asking the remote"), "{log}");
        }

        #[test]
        fn offline_mode_passes_on_the_tracking_ref_and_defers_without_it() {
            let f = Fixture::new("offline");
            let mut opts = f.opts();
            opts.network_push_check = false;
            let id = f.dispatch(PLAIN_TASK);
            let head = f.commit(&[("x.txt", b"x\n")]);
            f.push();
            f.stop(&head, 0);
            assert_eq!(
                auto_tick(&f.c, Some(id), &opts).unwrap().outcomes[0].verdict,
                Verdict::Passed
            );
            let id2 = f.dispatch("more\nacceptance: adversarial\nverify: true\n");
            let head2 = f.commit(&[("more.txt", b"m\n")]);
            f.stop(&head2, 0);
            let o = auto_tick(&f.c, Some(id2), &opts)
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o.verdict, Verdict::Deferred);
            assert!(o.detail.contains("offline mode"), "{}", o.detail);
            assert_eq!(f.row(id2).0, "review", "deferred leaves the row untouched");
        }

        #[test]
        fn unreachable_remote_defers_instead_of_bouncing() {
            let f = Fixture::new("nofetch");
            let id = f.dispatch(PLAIN_TASK);
            let head = f.commit(&[("x.txt", b"x\n")]);
            // Not pushed, and the origin now points nowhere: the checker can
            // neither confirm nor deny — the dispatch waits, the seat is not
            // bounced for the checker's network.
            git_in(
                &f.ws,
                &["remote", "set-url", "origin", "/nonexistent/origin.git"],
            );
            f.stop(&head, 0);
            let o = auto_tick(&f.c, Some(id), &f.opts())
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o.verdict, Verdict::Deferred);
            assert!(o.detail.contains("fetch origin main"), "{}", o.detail);
            assert_eq!(f.row(id).0, "review");
        }

        #[test]
        fn missing_or_non_image_screenshot_bounces() {
            let f = Fixture::new("shot");
            let task = "ui\nacceptance: adversarial\nverify: true\nscreenshot: nope.png\n";
            let (id, o) = f.run(task, &[("x.txt", b"x\n")], true);
            assert_eq!(o.verdict, Verdict::Failed);
            assert!(o.detail.contains("screenshot nope.png"), "{}", o.detail);
            assert_eq!(f.row(id).0, "review_failed");
            // An empty or non-image file counts as missing too (fresh seat:
            // the bounced row above is re-opened and competes for the stop).
            let f2 = Fixture::new("shot2");
            let task = "ui\nacceptance: adversarial\nverify: true\nscreenshot: fake.png\n";
            let (id2, o2) = f2.run(task, &[("fake.png", b"not an image\n")], true);
            assert_eq!(o2.verdict, Verdict::Failed);
            assert!(o2.detail.contains("screenshot fake.png"), "{}", o2.detail);
            assert_eq!(f2.row(id2).0, "review_failed");
        }

        #[test]
        fn unknown_or_malformed_head_bounces_before_anything_runs() {
            let f = Fixture::new("badhead");
            let id = f.dispatch(PLAIN_TASK);
            f.stop("deadbeef0000", 0);
            let o = auto_tick(&f.c, Some(id), &f.opts())
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o.verdict, Verdict::Failed);
            assert!(
                o.detail.contains("head deadbeef0000 is not a commit"),
                "{}",
                o.detail
            );
            // Shell metacharacters in the head never reach a command line.
            // (A fresh seat: the bounced row above is re-opened and would
            // compete with a same-second dispatch for the seat's stop.)
            let f2 = Fixture::new("badhead2");
            let id2 = f2.dispatch("x\nacceptance: adversarial\nverify: true\n");
            f2.stop("abc; touch /tmp/fleetd-check-pwned", 0);
            assert_eq!(f2.row(id2).0, "review");
            let o2 = auto_tick(&f2.c, Some(id2), &f2.opts())
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o2.verdict, Verdict::Failed);
            assert!(o2.detail.contains("is not a commit"), "{}", o2.detail);
            assert!(!Path::new("/tmp/fleetd-check-pwned").exists());
        }

        #[test]
        fn seat_without_a_local_checkout_is_skipped() {
            let f = Fixture::new("nocheckout");
            let c = &f.c;
            ledger::record_dispatch(c, "ghost-ship", PLAIN_TASK, Some("aaaa")).unwrap();
            let id = c.last_insert_rowid();
            let ev = SeatEvent {
                seat: "ghost-ship".into(),
                head: Some("bbbb".into()),
                open: Some(0),
                blocked: None,
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            };
            ledger::ingest(c, &ev).unwrap();
            let o = auto_tick(c, Some(id), &f.opts())
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o.verdict, Verdict::Skipped);
            assert!(o.detail.contains("no local checkout"), "{}", o.detail);
            assert_eq!(f.row(id).0, "review");
        }

        #[test]
        fn task_file_is_read_as_it_was_at_dispatch_not_as_edited_after() {
            let f = Fixture::new("taskfile");
            // The dispatcher commits a task book with a green verify block.
            let book = "do the thing\nacceptance: adversarial\nverify: true\n";
            let base = f.commit(&[("tasks/t.md", book.as_bytes())]);
            let path = f.ws.join("tasks/t.md");
            let id = f.dispatch(path.to_str().unwrap());
            f.c.execute(
                "UPDATE dispatches SET baseline_head=?1 WHERE id=?2",
                rusqlite::params![base, id],
            )
            .unwrap();
            // The seat then rewrites the book on disk (uncommitted) to make
            // the check fail — the checker must still see the baseline text.
            std::fs::write(
                &path,
                "do the thing\nacceptance: adversarial\nverify: false\n",
            )
            .unwrap();
            let head = f.commit(&[("work.txt", b"w\n")]);
            f.push();
            f.stop(&head, 0);
            assert_eq!(f.row(id).0, "review");
            let o = auto_tick(&f.c, Some(id), &f.opts())
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o.verdict, Verdict::Passed, "{}", o.detail);
            let log = std::fs::read_to_string(o.log.unwrap()).unwrap();
            assert!(log.contains("task text: task file at baseline"), "{log}");
        }

        #[test]
        fn queue_brief_is_the_trusted_task_text_and_a_pass_closes_the_job() {
            // GATE-QUEUE-E2E-001: the dispatcher dispatches
            // <home>/.fleetd/queue/<job>.md and the row carries the brief
            // written once at submit — the checker trusts that snapshot (a
            // queue path can never resolve at a git baseline, and the
            // on-disk fallback is untrusted by GATE-SPEC-SNAPSHOT-001), and
            // its pass closes the queue job with the same evidence.
            let f = Fixture::new("queuebrief");
            f.c.execute_batch(store::queue::ddl()).unwrap();
            let qfile = f.root.join(".fleetd/queue").join("j1.md");
            f.c
                .execute(
                    "INSERT INTO task_queue (id, repo, task_file, status, created_at, task_brief)
                     VALUES ('j1', 'r', ?1, 'delivered', 1, ?2)",
                    rusqlite::params![qfile.to_str().unwrap(), "do the thing\nverify: true\n"],
                )
                .unwrap();
            let id = f.dispatch(qfile.to_str().unwrap());
            // No file on disk at all — only the submit-time snapshot exists.
            let head = f.commit(&[("work.txt", b"w\n")]);
            f.push();
            f.stop(&head, 0);
            assert_eq!(f.row(id).0, "review");
            let o = auto_tick(&f.c, Some(id), &f.opts())
                .unwrap()
                .outcomes
                .pop()
                .unwrap();
            assert_eq!(o.verdict, Verdict::Passed, "{}", o.detail);
            let log = std::fs::read_to_string(o.log.unwrap()).unwrap();
            assert!(log.contains("task text: queue brief (submitted)"), "{log}");
            // The gate pass mirrored onto the queue row: same evidence as
            // the dispatch's, note carrying the dispatch (= attempt) id.
            let dev: String = f
                .c
                .query_row(
                    "SELECT evidence_path FROM dispatches WHERE id=?1",
                    rusqlite::params![id],
                    |r| r.get(0),
                )
                .unwrap();
            let (qst, qev, note): (String, Option<String>, Option<String>) = f
                .c
                .query_row(
                    "SELECT status, evidence_path, note FROM task_queue WHERE id='j1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(qst, "done");
            assert_eq!(qev.as_deref(), Some(dev.as_str()));
            assert!(
                note.unwrap_or_default().contains(&format!("dispatch {id}")),
                "note lost the dispatch id"
            );
        }

        #[test]
        fn default_branch_reads_origin_head_then_falls_back() {
            let f = Fixture::new("branch");
            // `push -u` creates refs/remotes/origin/main but not origin/HEAD.
            assert_eq!(default_branch(&f.ws).as_deref(), Some("main"));
            git_ok(&f.ws, &["remote", "set-head", "origin", "-a"]);
            assert_eq!(default_branch(&f.ws).as_deref(), Some("main"));
            assert_eq!(default_branch(Path::new("/nonexistent")), None);
        }

        #[test]
        fn scratch_ledger_env_reaches_the_commands() {
            let f = Fixture::new("env");
            let task = "env\nacceptance: adversarial\n\
                 verify: test \"$FLEETD_DB\" != \"$HOME/.fleetd/ledger.db\"\n\
                 verify: test -n \"$FLEETD_CHECK_DIR\"\n";
            let (id, o) = f.run(task, &[("x.txt", b"x\n")], true);
            assert_eq!(o.verdict, Verdict::Passed, "{}", o.detail);
            assert_eq!(f.row(id).0, "done");
        }

        #[test]
        fn only_filter_leaves_other_rows_alone() {
            let f = Fixture::new("only");
            let id = f.dispatch(PLAIN_TASK);
            let head = f.commit(&[("x.txt", b"x\n")]);
            f.push();
            f.stop(&head, 0);
            let id2 = f.dispatch("other\nacceptance: adversarial\nverify: false\n");
            let head2 = f.commit(&[("y.txt", b"y\n")]);
            f.push();
            f.stop(&head2, 0);
            let tick = auto_tick(&f.c, Some(id), &f.opts()).unwrap();
            assert_eq!(tick.outcomes.len(), 1);
            assert_eq!(tick.outcomes[0].verdict, Verdict::Passed);
            assert_eq!(f.row(id2).0, "review", "not the dispatch asked for");
            assert!(auto_tick(&f.c, Some(9999), &f.opts())
                .unwrap()
                .outcomes
                .is_empty());
        }
    }
}
