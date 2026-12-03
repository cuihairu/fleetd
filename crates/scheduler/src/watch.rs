//! taskwatch: the per-task watchdog face (FLEETD-TASKWATCH-001, 2026-11-29).
//! Every `queue submit` registers `check-task-<id>` on the existing jobs
//! cron (every 15m) running `fleetd taskwatch <id>`; each tick runs the
//! three checks from the task file:
//!
//! 1. heartbeat — claimed seat silent >5min → DEAD event (reclaim itself
//!    stays in the queue tick; the watchdog only announces).
//! 2. progress — the task repo's git HEAD; no change for 3 consecutive
//!    checks (~45min) → STALL event (never auto-kill; a human decides).
//! 3. acceptance — the task declares its evidence (`evidence: <path>` in
//!    the task text, or the row field a done attempt left); probe passes →
//!    auto `request_done` through the SAME GATE as a seat would take
//!    (self-check → done, adversarial/user-verify → review); probe fails
//!    while the seat is also gone → BLOCKED event.
//!
//! Watchdogs observe, notify (events + optional ntfy hook), and clean up
//! after themselves: a finished/cancelled job's cron entry is removed on
//! the next tick. Iron rule: never interrupt a running task.

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::jobs;
use store::queue::{self as task_queue, DoneOutcome};
use store::watch;

/// A seat heartbeat older than this is dead to the watchdog. Announcement
/// only — reclamation runs later on its own two horizons (the seat-ETA
/// sweep at 2x the task's eta, then the fixed 45-min queue backstop), so
/// this constant must stay well below both: the announcement may never
/// trail the reclaim it precedes (QUEUE-DOC-DRIFT-001).
const HEARTBEAT_STALE_SECS: i64 = 300;
/// No-progress checks before STALL (3 × 15m = 45min).
const STALL_AFTER_CHECKS: i64 = 3;
/// Re-announce an ongoing STALL every this many further no-change checks.
const STALL_REANNOUNCE_EVERY: i64 = 3;

/// Terminal statuses: the row can never come back to life, so the watchdog
/// tears itself down on the next tick. Keep this list in ONE place — adding
/// a new terminal status without updating it leaves a cron entry firing
/// forever, which is exactly the failure mode the self-check exists to
/// prevent (QUEUE-SKIP-001: `skipped` was missed on the first pass).
const TERMINAL_STATUSES: &[&str] = &["done", "dead", "failed", "skipped"];

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The cron entry name for a job's watchdog.
pub fn cron_name(job_id: &str) -> String {
    format!("check-task-{job_id}")
}

/// Register the watchdog for a freshly submitted job (submit face calls
/// this). The command uses the ABSOLUTE fleetd binary path — the cron
/// runner's environment must not depend on PATH lookup.
pub fn register(c: &Connection, job_id: &str, exe: &str) -> Result<()> {
    jobs::job_add(
        c,
        &cron_name(job_id),
        "every 15m",
        &format!("{exe} taskwatch {job_id}"),
    )?;
    Ok(())
}

/// Remove the watchdog (cron entry + state row). A missing cron entry is
/// fine (submit may never have registered one, or a previous tick already
/// tore it down); what must NOT happen silently is a leftover cron entry
/// that keeps firing forever — removal errors other than "absent" surface.
pub fn deregister(c: &Connection, job_id: &str) -> Result<()> {
    if jobs::job_exists(c, &cron_name(job_id))? {
        jobs::job_remove(c, &cron_name(job_id))?;
    }
    watch::delete(c, job_id)?;
    Ok(())
}

/// One watchdog tick for one job. Returns a short human status line.
pub fn run(c: &Connection, job_id: &str) -> Result<String> {
    let row = match task_queue::get_row(c, job_id) {
        Ok(r) => r,
        Err(_) => {
            // Job vanished from the queue (purged by hand): clean up and go.
            deregister(c, job_id)?;
            return Ok(format!("{job_id}: gone from queue, watchdog removed"));
        }
    };

    // Finished/cancelled jobs tear their watchdog down (acceptance: done →
    // the cron entry disappears without anyone remembering to remove it).
    if TERMINAL_STATUSES.contains(&row.status.as_str()) {
        deregister(c, job_id)?;
        return Ok(format!("{job_id}: {} — watchdog removed", row.status));
    }

    watch::ensure(c, job_id, &row.repo)?;

    // --- check 1: heartbeat (only meaningful while a seat holds it) ---
    if matches!(row.status.as_str(), "claimed" | "delivered" | "review") {
        let stale = row
            .heartbeat_at
            .map(|hb| unix_now() - hb > HEARTBEAT_STALE_SECS)
            .unwrap_or(false);
        if stale {
            // dead and blocked each announce on their own transition, so
            // they share the state cell as a composite ("dead", or
            // "dead+blocked" when the corpse also lost its deliverable) —
            // one column, two independent latches.
            let prev = watch::get(c, job_id)?
                .map(|w| w.last_state)
                .unwrap_or_default();
            let announce_dead = !prev.contains("dead");
            let (ev_missing, announce_blocked) = match declared_evidence(&row) {
                Some(ev) if !evidence_declared(&ev) => (Some(ev), !prev.contains("blocked")),
                _ => (None, false),
            };
            if announce_dead {
                emit(
                    c,
                    "dead",
                    job_id,
                    &row,
                    &format!(
                        "heartbeat silent >{HEARTBEAT_STALE_SECS}s (seat {})",
                        row.claimed_by.as_deref().unwrap_or("-")
                    ),
                )?;
            }
            if let (Some(evidence), true) = (&ev_missing, announce_blocked) {
                emit(
                    c,
                    "blocked",
                    job_id,
                    &row,
                    &format!("seat gone and declared evidence '{evidence}' missing/empty on disk"),
                )?;
            }
            let mut state = String::from("dead");
            if prev.contains("blocked") || announce_blocked {
                state.push_str("+blocked");
            }
            watch::mark_state(c, job_id, &state)?;
            let mut verdict =
                format!("{job_id}: DEAD (heartbeat stale), reclaim is the queue tick's job");
            if let Some(evidence) = ev_missing {
                verdict = format!(
                    "{verdict}; BLOCKED (declared evidence '{evidence}' never materialized)"
                );
            }
            return Ok(verdict);
        }
    }

    // --- check 2: progress (observable only when the repo is on this ship;
    // a seat working on another host is invisible here by design) ---
    if matches!(row.status.as_str(), "claimed" | "delivered") {
        if let Some(head) = repo_head(&row.repo) {
            let prev = watch::get(c, job_id)?.and_then(|w| w.last_head);
            match prev {
                None => {
                    // First observation: baseline, no verdict yet.
                    watch::observe_head(c, job_id, &head)?;
                }
                Some(p) if p == head => {
                    let n = watch::bump_stall(c, job_id)?;
                    if n >= STALL_AFTER_CHECKS {
                        let last = watch::get(c, job_id)?
                            .map(|w| w.last_state)
                            .unwrap_or_default();
                        let due = last != "stall" || n % STALL_REANNOUNCE_EVERY == 0;
                        if due {
                            emit(
                                c,
                                "stall",
                                job_id,
                                &row,
                                &format!(
                                    "no repo progress for {n} checks (~{}min) at {head}",
                                    n * 15
                                ),
                            )?;
                            watch::mark_state(c, job_id, "stall")?;
                        }
                    }
                }
                Some(_) => {
                    // Progress: reset silently (recovery needs no fanfare).
                    watch::observe_head(c, job_id, &head)?;
                }
            }
        }
    }

    // --- check 3: acceptance probe (claimed/delivered with a live
    // heartbeat; dead seats never get here — check 1 returned). The
    // declared evidence is the completion signal: present → auto
    // request_done through the SAME gate a seat takes. Missing evidence on
    // a live seat is just work in progress — the STALL check above covers
    // "no progress", and the corpse path in check 1 covers "died without
    // the deliverable". ---
    if matches!(row.status.as_str(), "claimed" | "delivered") {
        if let Some(evidence) = declared_evidence(&row) {
            if evidence_declared(&evidence) {
                // The watchdog marks done ON BEHALF OF the owner — the
                // GATE still decides (self-check → done, adversarial →
                // review), so no gate authority is bypassed here.
                let owner = row.claimed_by.clone().unwrap_or_default();
                match task_queue::request_done(c, job_id, &owner, &evidence) {
                    Ok(DoneOutcome::DirectDone) => {
                        deregister(c, job_id)?;
                        return Ok(format!("{job_id}: evidence verified, auto-done (watchdog)"));
                    }
                    Ok(DoneOutcome::Review) => {
                        return Ok(format!(
                            "{job_id}: evidence present, gate sends it to review"
                        ));
                    }
                    Err(e) => {
                        // Not the owner / wrong status: report, never force.
                        return Ok(format!("{job_id}: auto-done refused ({e})"));
                    }
                }
            }
        }
    }

    Ok(format!("{job_id}: watching (status {})", row.status))
}

/// The declared evidence path for a job: an explicit `queue done` attempt
/// wins (row field), else the task text may declare `evidence: <path>`
/// (same convention as `acceptance:`). None = nothing to probe.
fn declared_evidence(row: &task_queue::QueueRow) -> Option<String> {
    if let Some(p) = row.evidence_path.as_deref() {
        let p = p.trim();
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    // Inline brief first (SRCQUEUE-001 persistence): the task text lives
    // in the row; the file path is only a fallback for pre-v7 rows.
    let text = task_queue::task_body(row);
    fleetd_core::gate::parse_evidence(&text)
}

/// The evidence probe: the path must exist and carry content (a file with
/// bytes or a non-empty directory).
fn evidence_declared(path: &str) -> bool {
    let md = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if md.is_dir() {
        std::fs::read_dir(path)
            .map(|mut d| d.next().is_some())
            .unwrap_or(false)
    } else {
        md.len() > 0
    }
}

/// HEAD of the task's repo on THIS ship (the workdir norm:
/// ~/workspaces/<repo>). None when the dir or git is unavailable — an
/// unobservable seat never fabricates a STALL.
fn repo_head(repo: &str) -> Option<String> {
    let dir = home_workspaces().join(repo);
    if !dir.is_dir() {
        return None;
    }
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .to_string()
        .into()
}

fn home_workspaces() -> std::path::PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home).join("workspaces")
}

/// Watch event → the events ledger (board + /v1/events faces) and, when a
/// notify URL is configured (~/.fleetd/notify-url), a best-effort POST.
/// Watch failures never fail the check itself.
fn emit(
    c: &Connection,
    level: &str,
    job_id: &str,
    row: &task_queue::QueueRow,
    detail: &str,
) -> Result<()> {
    let kind = format!("task.watch.{level}");
    let note = format!(
        "job={job_id} repo={} status={} seat={} : {detail}",
        row.repo,
        row.status,
        row.claimed_by.as_deref().unwrap_or("-")
    );
    c.execute(
        "INSERT INTO events (ts, seat, kind, note) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![unix_now(), row.repo, kind, note],
    )?;
    eprintln!("[taskwatch] {kind} {note}");
    notify(level, &note);
    Ok(())
}

/// Optional push hook: `~/.fleetd/notify-url` holding an ntfy-style
/// POST endpoint. Absent = events-only (the board still shows it).
fn notify(level: &str, text: &str) {
    let url = std::env::var("FLEETD_NTFY_URL").ok().or_else(|| {
        let home = std::env::var("HOME").unwrap_or_default();
        std::fs::read_to_string(std::path::Path::new(&home).join(".fleetd/notify-url"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let Some(url) = url else { return };
    let body = format!("[{level}] {text}");
    let _ = std::process::Command::new("curl")
        .args([
            "-s",
            "-m",
            "5",
            "-H",
            "Content-Type: text/plain",
            "--data-binary",
            &body,
            &url,
        ])
        .output();
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::queue::submit;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA busy_timeout=2000;").unwrap();
        store::ledger::migrate(&c).unwrap();
        c
    }

    fn unique_task(dir: &std::path::Path, body: &str) -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SUFFIX: AtomicU32 = AtomicU32::new(0);
        let n = SUFFIX.fetch_add(1, Ordering::SeqCst);
        let p = dir.join(format!("watch-task-{}-{n}.md", unix_now()));
        std::fs::write(&p, body).unwrap();
        p.display().to_string()
    }

    /// A real local repo so the progress probe has something to observe.
    fn temp_repo(repo: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-watch-repo-{}-{repo}", unix_now()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .unwrap()
        };
        g(&["init", "-q"]);
        g(&["config", "user.email", "watch@test"]);
        g(&["config", "user.name", "watch"]);
        std::fs::write(dir.join("f.txt"), "one\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "one"]);
        dir
    }

    fn submit_job(c: &Connection, dir: &std::path::Path, repo: &str, text: &str) -> String {
        let tf = unique_task(dir, text);
        submit(c, &tf, repo, 5, true).unwrap()
    }

    /// Row status transition helper (simulating the queue lifecycle).
    fn force_claim(c: &Connection, id: &str, seat: &str) {
        c.execute(
            "UPDATE task_queue SET status='claimed', claimed_by=?1, heartbeat_at=?2 WHERE id=?3",
            rusqlite::params![seat, unix_now(), id],
        )
        .unwrap();
    }

    #[test]
    fn inactive_job_tears_down_watchdog() {
        let c = mem_db();
        let dir = std::env::temp_dir();
        let id = submit_job(&c, &dir, "demo", "acceptance: self-check\n");
        register(&c, &id, "/usr/bin/fleetd").unwrap();
        c.execute("UPDATE task_queue SET status='done' WHERE id=?1", [&id])
            .unwrap();
        let out = run(&c, &id).unwrap();
        assert!(out.contains("watchdog removed"), "{out}");
        assert!(!jobs::job_exists(&c, &cron_name(&id)).unwrap());
        assert!(watch::get(&c, &id).unwrap().is_none());
    }

    #[test]
    fn stale_heartbeat_announces_dead_once() {
        let c = mem_db();
        let dir = std::env::temp_dir();
        let id = submit_job(&c, &dir, "demo", "acceptance: self-check\n");
        force_claim(&c, &id, "seat-a");
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![unix_now() - 400, &id],
        )
        .unwrap();
        let out = run(&c, &id).unwrap();
        assert!(out.contains("DEAD"), "{out}");
        // second tick: same condition, no duplicate announcement
        let out2 = run(&c, &id).unwrap();
        assert!(out2.contains("DEAD"), "{out2}");
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='task.watch.dead'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "dead announces on transition only");
    }

    #[test]
    fn no_progress_three_checks_stalls_then_recovers() {
        let c = mem_db();
        let repo_dir = temp_repo("stallrepo");
        let repo_name = repo_dir.file_name().unwrap().to_string_lossy().to_string();
        // expose the repo under ~/workspaces so repo_head() finds it
        let ws = home_workspaces();
        std::fs::create_dir_all(&ws).unwrap();
        let link = ws.join(&repo_name);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&repo_dir, &link).unwrap();

        let id = submit_job(&c, &dir_unused(), &repo_name, "acceptance: self-check\n");
        force_claim(&c, &id, "seat-b");

        let out1 = run(&c, &id).unwrap(); // baseline
        assert!(out1.contains("watching"), "{out1}");
        run(&c, &id).unwrap(); // stall 1
        run(&c, &id).unwrap(); // stall 2
        let out4 = run(&c, &id).unwrap(); // stall 3 → announce
        assert!(
            out4.contains("STALL") || out4.contains("watching"),
            "{out4}"
        );
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='task.watch.stall'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "stall announces once per episode");

        // progress: new commit → counter resets, no further stall events
        let g = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(args)
                .output()
                .unwrap()
        };
        std::fs::write(repo_dir.join("f.txt"), "two\n").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "two"]);
        let out5 = run(&c, &id).unwrap();
        assert!(out5.contains("watching"), "{out5}");
        let row = watch::get(&c, &id).unwrap().unwrap();
        assert_eq!(row.stall_count, 0);

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&repo_dir);
    }

    fn dir_unused() -> std::path::PathBuf {
        std::env::temp_dir()
    }

    #[test]
    fn evidence_present_self_check_auto_dones_and_deregisters() {
        let c = mem_db();
        let dir = std::env::temp_dir();
        let id = submit_job(&c, &dir, "demo", "acceptance: self-check\n");
        force_claim(&c, &id, "seat-c");
        let ev = dir.join(format!("ev-{}.txt", unix_now()));
        std::fs::write(&ev, "evidence body").unwrap();
        c.execute(
            "UPDATE task_queue SET evidence_path=?1 WHERE id=?2",
            rusqlite::params![ev.display().to_string(), &id],
        )
        .unwrap();
        register(&c, &id, "/usr/bin/fleetd").unwrap();

        let out = run(&c, &id).unwrap();
        assert!(out.contains("auto-done"), "{out}");
        let status: String = c
            .query_row("SELECT status FROM task_queue WHERE id=?1", [&id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "done");
        assert!(!jobs::job_exists(&c, &cron_name(&id)).unwrap());
    }

    #[test]
    fn evidence_present_adversarial_goes_to_review_not_done() {
        // GATE integrity: the watchdog must not smuggle an adversarial
        // task past the review requirement.
        let c = mem_db();
        let dir = std::env::temp_dir();
        let id = submit_job(&c, &dir, "demo", "acceptance: adversarial\n");
        force_claim(&c, &id, "seat-d");
        let ev = dir.join(format!("ev-{}.txt", unix_now()));
        std::fs::write(&ev, "proof").unwrap();
        c.execute(
            "UPDATE task_queue SET evidence_path=?1 WHERE id=?2",
            rusqlite::params![ev.display().to_string(), &id],
        )
        .unwrap();
        let out = run(&c, &id).unwrap();
        assert!(out.contains("review"), "{out}");
        let status: String = c
            .query_row("SELECT status FROM task_queue WHERE id=?1", [&id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "review");
    }

    #[test]
    fn declared_but_missing_evidence_blocks_once() {
        let c = mem_db();
        let dir = std::env::temp_dir();
        let id = submit_job(&c, &dir, "demo", "acceptance: self-check\n");
        force_claim(&c, &id, "seat-e");
        c.execute(
            "UPDATE task_queue SET evidence_path=?1 WHERE id=?2",
            rusqlite::params!["/nonexistent/evidence/path.md", &id],
        )
        .unwrap();
        // A LIVE seat without evidence is just still working — no BLOCKED.
        let out = run(&c, &id).unwrap();
        assert!(out.contains("watching"), "{out}");
        let n0: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='task.watch.blocked'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n0, 0, "live seat must not be blocked for missing evidence");

        // Seat dies (heartbeat stale) with the declared evidence still
        // missing → BLOCKED announces, on transition only.
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![unix_now() - 400, &id],
        )
        .unwrap();
        run(&c, &id).unwrap();
        run(&c, &id).unwrap();
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind='task.watch.blocked'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "blocked announces on transition only");
    }

    #[test]
    fn task_text_evidence_auto_dones_without_row_field() {
        // The live path: the TASK declares evidence, the seat produces the
        // artifact, the watchdog verifies — no row field, no human.
        let c = mem_db();
        let dir = std::env::temp_dir();
        let ev = dir.join(format!("ev-tasktext-{}.md", unix_now()));
        std::fs::write(&ev, "# proof\n").unwrap();
        let id = submit_job(
            &c,
            &dir,
            "demo",
            &format!("acceptance: self-check\nevidence: {}\n", ev.display()),
        );
        force_claim(&c, &id, "seat-g");
        let out = run(&c, &id).unwrap();
        assert!(out.contains("auto-done"), "{out}");
        let status: String = c
            .query_row("SELECT status FROM task_queue WHERE id=?1", [&id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "done");
    }

    #[test]
    fn user_verify_never_auto_dones() {
        // Hard gate: user-verify evidence reaching the probe still lands in
        // review — the user verifies in person, the watchdog never closes it.
        let c = mem_db();
        let dir = std::env::temp_dir();
        let ev = dir.join(format!("ev-uv-{}.png", unix_now()));
        std::fs::write(&ev, b"png").unwrap();
        let id = submit_job(
            &c,
            &dir,
            "demo",
            &format!("acceptance: user-verify\nevidence: {}\n", ev.display()),
        );
        force_claim(&c, &id, "seat-h");
        let out = run(&c, &id).unwrap();
        assert!(out.contains("review"), "{out}");
        let status: String = c
            .query_row("SELECT status FROM task_queue WHERE id=?1", [&id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "review");
    }

    #[test]
    fn unobservable_repo_never_stalls() {
        let c = mem_db();
        let dir = std::env::temp_dir();
        let id = submit_job(
            &c,
            &dir,
            "no-such-repo-anywhere",
            "acceptance: self-check\n",
        );
        force_claim(&c, &id, "seat-f");
        for _ in 0..5 {
            let out = run(&c, &id).unwrap();
            assert!(out.contains("watching"), "{out}");
        }
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM events WHERE kind LIKE 'task.watch.%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "unobservable repo fabricates no events");
    }

    /// QUEUE-DOC-DRIFT-001: the watchdog's dead-seat announcement must
    /// always lead the reclaim horizons it precedes — 5 min sits well
    /// below both the 45-min queue backstop and the default 2x-eta sweep,
    /// so a seat is announced dead long before its work is taken back.
    #[test]
    fn announcement_leads_the_reclaim_horizons() {
        assert!(
            HEARTBEAT_STALE_SECS < fleetd_core::queue::RECLAIM_TIMEOUT_SECS,
            "announcement must precede the queue backstop"
        );
        assert!(
            HEARTBEAT_STALE_SECS < 2 * store::seatqueue::DEFAULT_ETA_SECS,
            "announcement must precede the default eta horizon"
        );
    }
}
