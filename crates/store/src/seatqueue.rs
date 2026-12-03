//! Seat-local working queue (TRAY-HEALTH-001, the GMP two-level model's
//! lower half). The global task_queue owns truth; this table mirrors, per
//! (seat, task), what the seat is actually holding right now:
//!
//! - pull: the dispatcher's handoff (global claimed -> delivered) writes a
//!   `pending` row — the seat has been handed the work but nothing has come
//!   back yet;
//! - progress: `report_progress` moves the row to `running` with a percent
//!   and optionally tightens the eta;
//! - liveness: every seat heartbeat (stop hook, MCP heartbeat) refreshes
//!   `heartbeat_at` on the seat's active rows;
//! - done: only a settled global row (done / review pass) moves the row to
//!   `done`; a dead-lettered or failed job expires it;
//! - reclaim: a heartbeat older than 2x eta pushes the global job back to
//!   `queued` (attempt+1, same dead-letter cap) so it can re-dispatch on
//!   any machine — the row itself reads `expired`.
//!
//! Rows are keyed (seat, task_id): a redispatch of the same task replaces
//! the row instead of stacking history.

use anyhow::Result;
use rusqlite::Connection;

/// Default eta for a handed-out task before any report narrows it. 2x eta
/// (3600 s) is the reclaim horizon; the fixed 45 min queue heartbeat
/// backstop (queue::RECLAIM_TIMEOUT_SECS) still guards claims that never
/// got a seat_queue row at all.
pub const DEFAULT_ETA_SECS: i64 = 1800;

/// Active local states: heartbeat-liveness applies to exactly these.
pub const ACTIVE_STATES: [&str; 2] = ["pending", "running"];

pub fn ddl() -> &'static str {
    "CREATE TABLE IF NOT EXISTS seat_queue (
        seat TEXT NOT NULL,
        task_id TEXT NOT NULL,
        state TEXT NOT NULL DEFAULT 'pending',
        progress INTEGER NOT NULL DEFAULT 0,
        eta_seconds INTEGER NOT NULL DEFAULT 1800,
        heartbeat_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (seat, task_id)
    );
    CREATE INDEX IF NOT EXISTS idx_seat_queue_seat ON seat_queue(seat, state);
    CREATE INDEX IF NOT EXISTS idx_seat_queue_task ON seat_queue(task_id);"
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

/// One row as the faces read it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SeatQueueRow {
    pub seat: String,
    pub task_id: String,
    pub state: String,
    pub progress: i64,
    pub eta_seconds: i64,
    pub heartbeat_at: i64,
    pub updated_at: i64,
}

/// The pull face: the global queue handed this task to this seat. Replaces
/// any previous row for the same (seat, task) — a redispatch restarts the
/// local mirror from `pending`.
pub fn pull_pending(c: &Connection, seat: &str, task_id: &str) -> Result<()> {
    let now = now_secs();
    c.execute(
        "INSERT INTO seat_queue (seat, task_id, state, progress, eta_seconds, heartbeat_at, updated_at)
         VALUES (?1, ?2, 'pending', 0, ?3, ?4, ?4)
         ON CONFLICT(seat, task_id) DO UPDATE SET
            state='pending', progress=0, eta_seconds=?3,
            heartbeat_at=?4, updated_at=?4",
        rusqlite::params![seat, task_id, DEFAULT_ETA_SECS, now],
    )?;
    Ok(())
}

/// Progress heartbeat from the seat (POST /v1/progress): percent 0-100,
/// optional tighter eta. Only an active row moves — a done/expired row
/// never resurrects on a late report. Returns false when no active row
/// matched (unknown task, already settled): the caller reports that as a
/// 404-shaped answer rather than pretending it stuck.
pub fn report_progress(
    c: &Connection,
    seat: &str,
    task_id: &str,
    percent: i64,
    eta_seconds: Option<i64>,
) -> Result<bool> {
    let now = now_secs();
    let percent = percent.clamp(0, 100);
    let rows = c.execute(
        "UPDATE seat_queue SET state='running', progress=?1,
             eta_seconds=COALESCE(?2, eta_seconds),
             heartbeat_at=?3, updated_at=?3
         WHERE seat=?4 AND task_id=?5 AND state IN ('pending','running')",
        rusqlite::params![percent, eta_seconds, now, seat, task_id],
    )?;
    Ok(rows == 1)
}

/// Seat liveness (stop-hook ingest, MCP heartbeat): refresh the seat's
/// active rows without touching state/progress. Returns rows refreshed.
pub fn heartbeat(c: &Connection, seat: &str) -> Result<usize> {
    let now = now_secs();
    let rows = c.execute(
        "UPDATE seat_queue SET heartbeat_at=?1, updated_at=?1
         WHERE seat=?2 AND state IN ('pending','running')",
        rusqlite::params![now, seat],
    )?;
    Ok(rows)
}

/// Settle rows for a task whose global row reached a terminal state:
/// `done` (request_done / review pass) or `expired` (dead letter / fail).
/// Every row mirroring that task settles, whatever seat held it.
pub fn finish_task(c: &Connection, task_id: &str, state: &str) -> Result<()> {
    let now = now_secs();
    c.execute(
        "UPDATE seat_queue SET state=?1, updated_at=?2 WHERE task_id=?3",
        rusqlite::params![state, now, task_id],
    )?;
    Ok(())
}

/// The eta-driven reclaim sweep (the two-level model's push-back): every
/// active row whose heartbeat is older than 2x its OWN eta requeues the
/// global job — unless the global row already left the claim (another
/// reclaim got there first, or the seat finished without reporting). The
/// horizon is evaluated per row in SQL (`heartbeat_at < now - 2 *
/// max(eta, 60)`), so a seat that advertised a short eta really is
/// reclaimed tighter than the fixed 45-min backstop; the global backstop
/// (`queue::RECLAIM_TIMEOUT_SECS`) stays the floor for claims whose
/// mirror row is missing or long-eta. Expired rows are swept once they
/// age past 24 h so the table stays a live view, not a log. Returns
/// (requeued global task ids, expired seat rows).
pub fn expire_stale(c: &Connection) -> Result<(Vec<String>, Vec<(String, String)>)> {
    let now = now_secs();
    let stale: Vec<(String, String, i64)> = {
        let mut st = c.prepare(
            "SELECT seat, task_id, eta_seconds FROM seat_queue
             WHERE state IN ('pending','running')
               AND heartbeat_at < ?1 - 2 * MAX(eta_seconds, 60)",
        )?;
        let out = st
            .query_map([now], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    let mut requeued = Vec::new();
    let mut expired = Vec::new();
    for (seat, task_id, eta) in stale {
        let horizon = now - 2 * eta.max(60);
        let row = match crate::queue::get_row(c, &task_id) {
            Ok(row) => row,
            Err(_) => {
                // Global row gone (archived): just settle the mirror.
                finish_task(c, &task_id, "expired")?;
                expired.push((seat, task_id));
                continue;
            }
        };
        if matches!(row.status.as_str(), "claimed" | "delivered")
            && row.claimed_by.as_deref() == Some(seat.as_str())
            && row.heartbeat_at.unwrap_or(0) < horizon
        {
            let next = row.attempt + 1;
            if dead_letter(next) {
                c.execute(
                    "UPDATE task_queue SET status='failed', attempt=?1,
                         claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                         completed_at=?2, note='dead letter: seat heartbeat timeout (2x eta)'
                     WHERE id=?3",
                    rusqlite::params![next, now, task_id],
                )?;
                crate::queue::bump_writes();
            } else {
                c.execute(
                    "UPDATE task_queue SET status='queued', attempt=?1,
                         claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                         note='reclaimed: seat heartbeat timeout (2x eta)'
                     WHERE id=?2",
                    rusqlite::params![next, task_id],
                )?;
                crate::queue::bump_writes();
                requeued.push(task_id.clone());
            }
        }
        finish_task(c, &task_id, "expired")?;
        expired.push((seat, task_id));
    }
    // Housekeeping: settled rows older than a day leave the live table
    // (the global queue keeps the history).
    c.execute(
        "DELETE FROM seat_queue WHERE state NOT IN ('pending','running')
           AND updated_at < ?1",
        [now - 24 * 3600],
    )?;
    Ok((requeued, expired))
}

/// Every row (the health face's join input).
pub fn rows(c: &Connection) -> Result<Vec<SeatQueueRow>> {
    let mut st = c.prepare(
        "SELECT seat, task_id, state, progress, eta_seconds, heartbeat_at, updated_at
         FROM seat_queue ORDER BY seat, task_id",
    )?;
    let out = st
        .query_map([], |r| {
            Ok(SeatQueueRow {
                seat: r.get(0)?,
                task_id: r.get(1)?,
                state: r.get(2)?,
                progress: r.get(3)?,
                eta_seconds: r.get(4)?,
                heartbeat_at: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(out)
}

/// A seat's active row, if any (the tray detail face).
pub fn active_for_seat(c: &Connection, seat: &str) -> Result<Option<SeatQueueRow>> {
    Ok(rows(c)?
        .into_iter()
        .find(|r| r.seat == seat && ACTIVE_STATES.contains(&r.state.as_str())))
}

/// Dead-letter access for the reclaim sweep (fleetd_core::queue owns the
/// cap); kept as a local alias so the sweep reads the way queue.rs does.
fn dead_letter(attempt_after_increment: i64) -> bool {
    fleetd_core::queue::dead_letter(attempt_after_increment)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        ledger::migrate(&c).unwrap();
        c
    }

    fn seed_task(c: &Connection, id: &str, seat: &str, status: &str, hb: i64) {
        let now = now_secs();
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, status, claimed_by, created_at, heartbeat_at)
             VALUES (?1, ?2, '/tmp/x.md', ?3, ?2, ?4, ?5)",
            rusqlite::params![id, seat, status, now, hb],
        )
        .unwrap();
    }

    #[test]
    fn pull_then_progress_then_done() {
        let c = db();
        pull_pending(&c, "kode", "j1").unwrap();
        let row = active_for_seat(&c, "kode").unwrap().unwrap();
        assert_eq!(row.state, "pending");
        assert_eq!(row.progress, 0);
        assert_eq!(row.eta_seconds, DEFAULT_ETA_SECS);

        assert!(report_progress(&c, "kode", "j1", 40, Some(600)).unwrap());
        let row = active_for_seat(&c, "kode").unwrap().unwrap();
        assert_eq!(row.state, "running");
        assert_eq!(row.progress, 40);
        assert_eq!(row.eta_seconds, 600);

        // Out-of-range percent clamps; a settled row never resurrects.
        assert!(report_progress(&c, "kode", "j1", 150, None).unwrap());
        assert_eq!(active_for_seat(&c, "kode").unwrap().unwrap().progress, 100);
        finish_task(&c, "j1", "done").unwrap();
        assert!(!report_progress(&c, "kode", "j1", 10, None).unwrap());
        assert_eq!(rows(&c).unwrap()[0].state, "done");
    }

    #[test]
    fn heartbeat_touches_only_active_rows_of_that_seat() {
        let c = db();
        pull_pending(&c, "kode", "j1").unwrap();
        pull_pending(&c, "falcon", "j2").unwrap();
        finish_task(&c, "j2", "done").unwrap();
        assert_eq!(heartbeat(&c, "kode").unwrap(), 1);
        assert_eq!(heartbeat(&c, "ghost").unwrap(), 0);
    }

    #[test]
    fn stale_heartbeat_requeues_global_and_expires_local() {
        let c = db();
        let old = now_secs() - 3 * DEFAULT_ETA_SECS;
        pull_pending(&c, "kode", "j1").unwrap();
        // Backdate both the mirror and the global claim so the row is far
        // past 2x eta.
        c.execute(
            "UPDATE seat_queue SET heartbeat_at=?1 WHERE task_id='j1'",
            [old],
        )
        .unwrap();
        seed_task(&c, "j1", "kode", "delivered", old);
        let (requeued, expired) = expire_stale(&c).unwrap();
        assert_eq!(requeued, vec!["j1".to_string()]);
        assert_eq!(expired.len(), 1);
        let status: String = c
            .query_row("SELECT status FROM task_queue WHERE id='j1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "queued");
        let note: String = c
            .query_row("SELECT note FROM task_queue WHERE id='j1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(note.contains("2x eta"), "{note}");
    }

    /// QUEUE-DOC-DRIFT-001: a seat that advertised a short eta is
    /// reclaimed on its own horizon, not the 2x-default mark — 10 min of
    /// silence on a 60 s eta (horizon 2 min) must already requeue, where
    /// the old 2x-default SELECT prefilter let the row sit until the 1 h
    /// mark and the fixed 45-min backstop won the wall-clock race.
    #[test]
    fn short_eta_reclaims_on_its_own_tighter_horizon() {
        let c = db();
        pull_pending(&c, "kode", "j1").unwrap();
        report_progress(&c, "kode", "j1", 10, Some(60)).unwrap();
        // 10 min silent: past 2x its declared eta, far inside 2x default.
        let hb = now_secs() - 600;
        c.execute(
            "UPDATE seat_queue SET heartbeat_at=?1 WHERE task_id='j1'",
            [hb],
        )
        .unwrap();
        seed_task(&c, "j1", "kode", "claimed", hb);
        let (requeued, expired) = expire_stale(&c).unwrap();
        assert_eq!(
            requeued,
            vec!["j1".to_string()],
            "short eta reclaims tighter than 2x default"
        );
        assert_eq!(expired.len(), 1);
    }

    #[test]
    fn fresh_heartbeat_and_settled_global_are_left_alone() {
        let c = db();
        pull_pending(&c, "kode", "j1").unwrap();
        seed_task(&c, "j1", "kode", "delivered", now_secs());
        let (requeued, expired) = expire_stale(&c).unwrap();
        assert!(requeued.is_empty() && expired.is_empty());

        // Global row already requeued by the fixed backstop: the mirror
        // still expires, but the global row keeps its status and the job is
        // not double-counted.
        pull_pending(&c, "falcon", "j2").unwrap();
        c.execute(
            "UPDATE seat_queue SET heartbeat_at=?1 WHERE task_id='j2'",
            [now_secs() - 3 * DEFAULT_ETA_SECS],
        )
        .unwrap();
        seed_task(&c, "j2", "falcon", "queued", now_secs());
        let (requeued, _) = expire_stale(&c).unwrap();
        assert!(requeued.is_empty());
        let status: String = c
            .query_row("SELECT status FROM task_queue WHERE id='j2'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(status, "queued");
    }

    #[test]
    fn old_settled_rows_are_swept() {
        let c = db();
        pull_pending(&c, "kode", "j1").unwrap();
        finish_task(&c, "j1", "done").unwrap();
        let old = now_secs() - 25 * 3600;
        c.execute(
            "UPDATE seat_queue SET updated_at=?1 WHERE task_id='j1'",
            [old],
        )
        .unwrap();
        expire_stale(&c).unwrap();
        assert!(rows(&c).unwrap().is_empty());
    }
}
