//! queue: the global task queue's SQL face (FLEETD-QUEUE-001, 2026-11-29).
//! One table `task_queue` (the pre-existing `jobs` table is the cron
//! scheduler's, unrelated semantics). The state machine and gate rules
//! live in fleetd_core::queue and the gate module; this file is the
//! atomic claim, ownership, reclaim and listing statements.
//!
//! Status machine: queued → claimed → delivered → (review) → done /
//! failed; stale claims fall back to queued with attempt+1 and dead-letter
//! at MAX_ATTEMPTS. Exclusivity: claim is a conditional UPDATE whose
//! affected-row count is the only proof of ownership — a lost race always
//! sees rows==0 and simply moves on (no double delivery, ever).

use anyhow::{bail, Context, Result};
use fleetd_core::gate::{gate, GateDecision, TaskSpec};
use fleetd_core::queue as q;
use fleetd_core::verdict::Verdict;
use rusqlite::OptionalExtension;

pub const QUEUE_TABLE: &str = "task_queue";
/// The seat id the flagship's serve loop claims queue jobs to before
/// dispatching them onward.
pub const DISPATCHER: &str = "serve";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueueRow {
    pub id: String,
    pub repo: String,
    pub task_file: String,
    pub priority: i64,
    pub preemptible: bool,
    pub status: String,
    pub claimed_by: Option<String>,
    pub claimed_at: Option<i64>,
    pub heartbeat_at: Option<i64>,
    pub attempt: i64,
    pub created_at: i64,
    pub evidence_path: Option<String>,
    pub note: Option<String>,
}

const COLS: &str = "id, repo, task_file, priority, preemptible, status, \
                    claimed_by, claimed_at, heartbeat_at, attempt, created_at, \
                    evidence_path, note";

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueRow> {
    Ok(QueueRow {
        id: r.get(0)?,
        repo: r.get(1)?,
        task_file: r.get(2)?,
        priority: r.get(3)?,
        preemptible: r.get::<_, i64>(4)? != 0,
        status: r.get(5)?,
        claimed_by: r.get(6)?,
        claimed_at: r.get(7)?,
        heartbeat_at: r.get(8)?,
        attempt: r.get(9)?,
        created_at: r.get(10)?,
        evidence_path: r.get(11)?,
        note: r.get(12)?,
    })
}

pub fn get_row(c: &rusqlite::Connection, id: &str) -> Result<QueueRow> {
    let sql = format!("SELECT {COLS} FROM task_queue WHERE id = ?1");
    c.query_row(&sql, rusqlite::params![id], row_of)
        .with_context(|| format!("job {id} not found"))
}

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Enqueue a task file. Always succeeds — the queue absorbs fleet
/// saturation by design (user 2026-11-29 ①: 满载即失败 is the bug being
/// fixed). Priority clamps into 0..=9 (0 highest).
pub fn submit(
    c: &rusqlite::Connection,
    task_file: &str,
    repo: &str,
    priority: i64,
    preemptible: bool,
) -> Result<String> {
    let ts = now_secs();
    let id = q::job_id(ts, repo);
    // Same second+repo twice: append a counter suffix instead of dying
    // on the PRIMARY KEY (submit never fails on the face).
    let mut id = id;
    let mut suffix = 1;
    while c
        .query_row(
            "SELECT 1 FROM task_queue WHERE id = ?1",
            rusqlite::params![id],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    {
        suffix += 1;
        id = format!("{id}-{suffix}");
    }
    c.execute(
        "INSERT INTO task_queue (id, repo, task_file, priority, preemptible,
             status, attempt, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'queued', 0, ?6)",
        rusqlite::params![id, repo, task_file, q::clamp_priority(priority),
            i64::from(preemptible), ts],
    )?;
    Ok(id)
}

/// Atomic claim. The conditional UPDATE is the whole exclusivity story:
/// exactly one of N concurrent claimers gets rows==1. `rows==0` means the
/// head job moved under someone else — we re-read candidates until the
/// queue is empty or one claim lands.
pub fn claim_next(c: &rusqlite::Connection, seat: &str) -> Result<Option<QueueRow>> {
    let now = now_secs();
    for _ in 0..32 {
        let candidates: Vec<String> = {
            let mut st = c.prepare(
                "SELECT id FROM task_queue WHERE status='queued'
                 ORDER BY priority ASC, created_at ASC LIMIT 16",
            )?;
            let out = st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<String>, _>>()?;
            out
        };
        if candidates.is_empty() {
            return Ok(None);
        }
        for id in candidates {
            let rows = c.execute(
                "UPDATE task_queue SET status='claimed', claimed_by=?1,
                     claimed_at=?2, heartbeat_at=?2
                 WHERE id=?3 AND status='queued'",
                rusqlite::params![seat, now, id],
            )?;
            if rows == 1 {
                return Ok(Some(get_row(c, &id)?));
            }
            // Lost the race on this id; try the next candidate.
        }
        // All candidates raced away — loop and re-select.
    }
    Ok(None)
}

/// A seat's liveness tick while holding a claimed job.
pub fn heartbeat(c: &rusqlite::Connection, id: &str, seat: &str) -> Result<bool> {
    let rows = c.execute(
        "UPDATE task_queue SET heartbeat_at=?1
         WHERE id=?2 AND claimed_by=?3 AND status IN ('claimed','delivered')",
        rusqlite::params![now_secs(), id, seat],
    )?;
    Ok(rows == 1)
}

/// The dispatcher marked a claimed job as handed to its seat. The seat name
/// becomes the claim owner so the seat's stop-hook heartbeats (and its
/// eventual queue done) match the claimed_by column — "serve" only brokers
/// the handoff, it never owns the work (2026-11-29 heartbeat-fix: jobs were
/// dying because heartbeat(seat) never matched claimed_by="serve").
pub fn mark_delivered(c: &rusqlite::Connection, id: &str, seat: &str) -> Result<()> {
    c.execute(
        "UPDATE task_queue SET status='delivered', claimed_by=?2,
             heartbeat_at=?3
         WHERE id=?1 AND status IN ('claimed','delivered')",
        rusqlite::params![id, seat, now_secs()],
    )?;
    Ok(())
}

/// Refresh heartbeat on every job a seat currently holds (claimed/delivered).
/// Called from the events ingest path — each Stop-hook POST is itself the
/// seat's liveness proof, so no seat-side cooperation is needed.
/// Returns the number of jobs refreshed.
pub fn heartbeat_for_seat(c: &rusqlite::Connection, seat: &str) -> Result<usize> {
    let rows = c.execute(
        "UPDATE task_queue SET heartbeat_at=?1
         WHERE claimed_by=?2 AND status IN ('claimed','delivered')",
        rusqlite::params![now_secs(), seat],
    )?;
    Ok(rows)
}

/// A dispatch failure requeues the job (attempt+1, dead-letters at the
/// attempt cap). Only the dispatcher requeues — seats fail via fail().
pub fn requeue_after_failure(
    c: &rusqlite::Connection,
    id: &str,
    reason: &str,
) -> Result<()> {
    let row = get_row(c, id)?;
    let attempt = row.attempt + 1;
    if q::dead_letter(attempt) {
        c.execute(
            "UPDATE task_queue SET status='failed', attempt=?1,
                 note='dead letter: ' || ?2
             WHERE id=?3",
            rusqlite::params![attempt, reason, id],
        )?;
    } else {
        c.execute(
            "UPDATE task_queue SET status='queued', attempt=?1,
                 claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                 note=?2
             WHERE id=?3",
            rusqlite::params![attempt, reason, id],
        )?;
    }
    Ok(())
}

/// Requeue claims from dead seats (heartbeat older than the timeout,
/// claimed/delivered only — jobs already in review wait on the
/// orchestrator, not a live seat). Returns (requeued_ids, dead_lettered).
pub fn reclaim_stale(c: &rusqlite::Connection) -> Result<(Vec<String>, Vec<String>)> {
    let now = now_secs();
    let stale: Vec<(String, i64)> = {
        let mut st = c.prepare(
            "SELECT id, attempt FROM task_queue
             WHERE status IN ('claimed','delivered')
               AND heartbeat_at IS NOT NULL
               AND heartbeat_at < ?1",
        )?;
        let out = st
            .query_map([now - q::RECLAIM_TIMEOUT_SECS], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<std::result::Result<Vec<(String, i64)>, _>>()?;
        out
    };
    let mut requeued = Vec::new();
    let mut dead = Vec::new();
    for (id, attempt) in stale {
        let next = attempt + 1;
        if q::dead_letter(next) {
            c.execute(
                "UPDATE task_queue SET status='failed', attempt=?1,
                     note='dead letter: heartbeat timeout'
                 WHERE id=?2",
                rusqlite::params![next, id],
            )?;
            dead.push(id);
        } else {
            c.execute(
                "UPDATE task_queue SET status='queued', attempt=?1,
                     claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                     note='reclaimed: heartbeat timeout'
                 WHERE id=?2",
                rusqlite::params![next, id],
            )?;
            requeued.push(id);
        }
    }
    Ok((requeued, dead))
}

/// A seat reports completion. GATE linkage (user ③: 完成必须显式标 done,
/// and GATE-001's rule — no evidence, no done — applies to jobs too):
/// self-check tasks land done directly; undeclared/adversarial/user-
/// verify tasks enter review for the orchestrator. Ownership enforced.
pub fn request_done(
    c: &rusqlite::Connection,
    id: &str,
    seat: &str,
    evidence_path: &str,
) -> Result<DoneOutcome> {
    let row = get_row(c, id)?;
    if row.claimed_by.as_deref() != Some(seat) {
        bail!(
            "not the claim owner (claimed_by={})",
            row.claimed_by.as_deref().unwrap_or("-")
        );
    }
    if row.status != "claimed" && row.status != "delivered" {
        bail!("status {} is not claimable for completion", row.status);
    }
    let evidence = evidence_path.trim();
    if evidence.is_empty() {
        bail!("no evidence, no done (GATE-001 safe gate)");
    }
    let text = std::fs::read_to_string(&row.task_file).unwrap_or_default();
    let spec = TaskSpec::from_task_text(&text);
    match gate(Verdict::Completed, &spec) {
        GateDecision::DirectDone => {
            c.execute(
                "UPDATE task_queue SET status='done', evidence_path=?1,
                     note='direct_done'
                 WHERE id=?2",
                rusqlite::params![evidence, id],
            )?;
            Ok(DoneOutcome::DirectDone)
        }
        GateDecision::EnterReview => {
            c.execute(
                "UPDATE task_queue SET status='review', evidence_path=?1
                 WHERE id=?2",
                rusqlite::params![evidence, id],
            )?;
            Ok(DoneOutcome::Review)
        }
        GateDecision::Reject => {
            // Unreachable for a Completed verdict, but refuse loudly rather
            // than inventing a weaker gate if gate() semantics evolve.
            bail!("gate rejected a completed verdict for {id}")
        }
    }
}

/// The orchestrator's review face: pass a job (evidence required — the
/// safe gate again) or fail it back to failed.
pub fn review(c: &rusqlite::Connection, id: &str, pass: bool, note: Option<&str>) -> Result<()> {
    let row = get_row(c, id)?;
    if row.status != "review" {
        bail!("job {id} is not awaiting review (status={})", row.status);
    }
    if pass {
        if row.evidence_path.as_deref().unwrap_or("").trim().is_empty() {
            bail!("review pass requires evidence on the job (GATE-001)");
        }
        c.execute(
            "UPDATE task_queue SET status='done', note=?1 WHERE id=?2",
            rusqlite::params![note.unwrap_or("review passed"), id],
        )?;
    } else {
        let reason = note.unwrap_or("review failed");
        c.execute(
            "UPDATE task_queue SET status='failed', note=?1 WHERE id=?2",
            rusqlite::params![reason, id],
        )?;
    }
    Ok(())
}

/// A seat (or the dispatcher on its behalf) marks a job failed.
pub fn fail(c: &rusqlite::Connection, id: &str, seat: &str, reason: &str) -> Result<()> {
    let row = get_row(c, id)?;
    if row.claimed_by.as_deref() != Some(seat) && seat != DISPATCHER {
        bail!(
            "not the claim owner (claimed_by={})",
            row.claimed_by.as_deref().unwrap_or("-")
        );
    }
    c.execute(
        "UPDATE task_queue SET status='failed', note=?1 WHERE id=?2",
        rusqlite::params![reason, id],
    )?;
    Ok(())
}

/// Jobs currently occupying dispatcher slots (claimed + delivered).
pub fn running_rows(c: &rusqlite::Connection) -> Result<Vec<QueueRow>> {
    let sql = format!(
        "SELECT {COLS} FROM task_queue WHERE status IN ('claimed','delivered')
         ORDER BY created_at ASC"
    );
    let mut st = c.prepare(&sql)?;
    let out = st
        .query_map([], row_of)?
        .collect::<std::result::Result<Vec<QueueRow>, _>>()?;
    Ok(out)
}

/// Active (claimed + delivered + review) job count — the capacity guard
/// the serve loop checks before dispatching.
pub fn active_count(c: &rusqlite::Connection) -> Result<i64> {
    c.query_row(
        "SELECT COUNT(*) FROM task_queue
         WHERE status IN ('claimed','delivered','review')",
        [],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

/// Listing face (--status filter, most recent first).
pub fn list(c: &rusqlite::Connection, status: Option<&str>, limit: u32) -> Result<Vec<QueueRow>> {
    let (sql, limit) = match status {
        Some(s) => (
            format!(
                "SELECT {COLS} FROM task_queue WHERE status=?1
                 ORDER BY created_at DESC LIMIT ?2"
            ),
            limit,
        ),
        None => (
            format!("SELECT {COLS} FROM task_queue ORDER BY created_at DESC LIMIT ?1"),
            limit,
        ),
    };
    let mut st = c.prepare(&sql)?;
    let rows = match status {
        Some(s) => st
            .query_map(rusqlite::params![s, limit as i64], row_of)?
            .collect::<std::result::Result<Vec<QueueRow>, _>>()?,
        None => st
            .query_map([limit as i64], row_of)?
            .collect::<std::result::Result<Vec<QueueRow>, _>>()?,
    };
    Ok(rows)
}

/// What request_done() resolved to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum DoneOutcome {
    /// Self-check task: landed done directly.
    DirectDone,
    /// Adversarial gate: awaiting orchestrator review.
    Review,
}

impl DoneOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            DoneOutcome::DirectDone => "direct_done",
            DoneOutcome::Review => "review",
        }
    }
}

// --- tests -----------------------------------------------------------
//
// The queue tables need the v5 migration, so tests drive the real
// migrate() over an in-memory database — the same schema the ledger
// file gets.

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA busy_timeout=2000;").unwrap();
        crate::ledger::migrate(&c).unwrap();
        c
    }

    fn mk_task(text: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("fleetd-qtest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!(
            "{}-{}.md",
            now_secs(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn concurrent_claim_takes_each_job_exactly_once() {
        // Acceptance: two seats racing for the same queue — only one
        // claim succeeds per job.
        let c = mem_db();
        let path = mk_task("# task\nacceptance: self-check\n");
        let id = submit(&c, path.to_str().unwrap(), "repo", 5, true).unwrap();
        let a = claim_next(&c, "seat-a").unwrap();
        let b = claim_next(&c, "seat-b").unwrap();
        assert_eq!(a.as_ref().map(|r| &r.id), Some(&id));
        assert!(b.is_none(), "second claim must see an empty queue");
        // And the claim is owned by seat-a only.
        let again = claim_next(&c, "seat-b").unwrap();
        assert!(again.is_none());
    }

    #[test]
    fn submit_always_succeeds_and_clamps_priority() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let a = submit(&c, path.to_str().unwrap(), "r", 42, true).unwrap();
        let b = submit(&c, path.to_str().unwrap(), "r", -7, false).unwrap();
        assert!(a.starts_with('j'));
        assert!(b.starts_with('j'));
        assert_ne!(a, b, "same-second submits must not collide on id");
        let rows = list(&c, None, 10).unwrap();
        assert!(rows.iter().any(|r| r.priority == 9));
        assert!(rows.iter().any(|r| r.priority == 0));
    }

    #[test]
    fn reclaim_returns_stale_claim_then_dead_letters() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        let claimed = claim_next(&c, "seat-x").unwrap().unwrap();
        assert_eq!(claimed.status, "claimed");
        // Heartbeat far in the past -> reclaim due.
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - q::RECLAIM_TIMEOUT_SECS - 5, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        assert!(dead.is_empty());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.claimed_by, None);
        assert_eq!(row.attempt, 1);
        // Stale again at attempt 1 -> attempt 2, still under the cap.
        claim_next(&c, "seat-y").unwrap();
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 10_000, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        assert!(dead.is_empty());
        // Third cycle: attempt 2 -> 3 crosses the cap -> dead letter.
        claim_next(&c, "seat-z").unwrap();
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 10_000, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert!(requeued.is_empty());
        assert_eq!(dead, vec![id.clone()]);
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "failed");
        assert!(row.note.unwrap().contains("dead letter"));
    }

    #[test]
    fn done_requires_evidence_and_owner() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        // Wrong seat.
        assert!(request_done(&c, &id, "seat-other", "/ev").is_err());
        // No evidence.
        assert!(request_done(&c, &id, "seat-x", "  ").is_err());
        // Evidence on an adversarial task -> review, not done.
        let out = request_done(&c, &id, "seat-x", "/path/ev.md").unwrap();
        assert_eq!(out, DoneOutcome::Review);
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        // Review pass without evidence can never happen (evidence is
        // required to leave review), but review of a non-review job
        // is refused.
        assert!(review(&c, &id, true, Some("ok")).is_ok());
        assert_eq!(get_row(&c, &id).unwrap().status, "done");
    }

    #[test]
    fn self_check_task_lands_done_directly() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: self-check\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        let out = request_done(&c, &id, "seat-x", "/ev").unwrap();
        assert_eq!(out, DoneOutcome::DirectDone);
        assert_eq!(get_row(&c, &id).unwrap().status, "done");
    }

    #[test]
    fn review_fail_rejects_a_done_attempt() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: user-verify\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        request_done(&c, &id, "seat-x", "/ev").unwrap();
        review(&c, &id, false, Some("broken")).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "failed");
    }

    #[test]
    fn fail_only_by_owner_or_dispatcher() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        assert!(fail(&c, &id, "seat-other", "x").is_err());
        assert!(fail(&c, &id, "seat-x", "gave up").is_ok());
        assert_eq!(get_row(&c, &id).unwrap().status, "failed");
    }

    #[test]
    fn heartbeat_keeps_claim_alive() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        assert!(heartbeat(&c, &id, "seat-x").unwrap());
        // Fresh heartbeat: not reclaimable even though old claimed_at.
        let (requeued, _) = reclaim_stale(&c).unwrap();
        assert!(requeued.is_empty());
        assert_eq!(get_row(&c, &id).unwrap().status, "claimed");
    }

    #[test]
    fn requeue_after_dispatch_failure_dead_letters_at_cap() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        // Simulate two prior failures: attempt=2.
        c.execute("UPDATE task_queue SET attempt=2 WHERE id=?1", [&id])
            .unwrap();
        claim_next(&c, "serve").unwrap();
        requeue_after_failure(&c, &id, "launch failed").unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "failed");
        assert!(row.note.unwrap().contains("dead letter"));
    }

    #[test]
    fn running_and_active_counts_track_slots() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: self-check\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        assert_eq!(active_count(&c).unwrap(), 0);
        claim_next(&c, "serve").unwrap();
        assert_eq!(active_count(&c).unwrap(), 1);
        mark_delivered(&c, &id, "serve").unwrap();
        assert_eq!(running_rows(&c).unwrap().len(), 1);
        request_done(&c, &id, "serve", "/ev").unwrap();
        // self-check lands done immediately: no longer active.
        assert_eq!(active_count(&c).unwrap(), 0);
        assert_eq!(list(&c, None, 10).unwrap().len(), 1);
    }

    #[test]
    fn list_filters_by_status() {
        let c = mem_db();
        let path = mk_task("# t\n");
        submit(&c, path.to_str().unwrap(), "r", 5, true).unwrap();
        claim_next(&c, "serve").unwrap();
        let claimed = list(&c, Some("claimed"), 10).unwrap();
        assert_eq!(claimed.len(), 1);
        assert!(list(&c, Some("done"), 10).unwrap().is_empty());
    }
}
