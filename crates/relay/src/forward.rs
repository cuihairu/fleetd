//! Forwarding face: the pull task queue and pending deliveries (the flagship
//! enqueues, a ship's heartbeat takes them). Split out of relay.rs by
//! responsibility on 2026-11-27 (registry / summary / forwarding).

use anyhow::{Context, Result};
use register::registry::db;
use rusqlite::{Connection, OptionalExtension};

use crate::relay::LaunchFailure;

/// Pending pull-dispatch handed back on the next heartbeat.
#[derive(Debug, serde::Serialize)]
pub struct PullDispatch {
    pub id: String,
    pub task_text: String,
    pub repo: String,
}

/// How long a handed-out pull dispatch may sit un-acked before the
/// flagship presumes the response was lost (or the ship died mid-exit)
/// and hands it out again. Heartbeats land every ~2 min and the ack rides
/// the very next beat, so ten minutes is five chances to confirm.
pub const PULL_RECLAIM_SECS: i64 = 10 * 60;

/// Oldest pending pull task for `seat`, if any (consumed on handout).
/// RELAY-PULL-ACK-001: the claim is the CAS — the conditional UPDATE with
/// the state precondition and the affected-row count is the only proof of
/// ownership, so two concurrent heartbeats cannot both walk away with the
/// same task, and a failed write can no longer silently skip the flip
/// (the old read-then-unconditional-write handed the same task out twice).
pub(crate) fn pending_pull(c: &Connection, seat: &str) -> Result<Option<PullDispatch>> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    for _ in 0..32 {
        let candidate: Option<String> = c
            .query_row(
                "SELECT id FROM tasks
                 WHERE host = ?1 AND state = 'pending-pull'
                 ORDER BY created_at LIMIT 1",
                [seat],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = candidate else {
            return Ok(None);
        };
        let claimed = c.execute(
            "UPDATE tasks SET state = 'dispatched', dispatched_at = ?2
             WHERE id = ?1 AND state = 'pending-pull'",
            rusqlite::params![id, now],
        )?;
        if claimed == 0 {
            // Raced away — try the next candidate.
            continue;
        }
        let (task_file, repo): (String, String) = c.query_row(
            "SELECT task_file, repo FROM tasks WHERE id = ?1",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let text = std::fs::read_to_string(&task_file).unwrap_or_default();
        let _ = register::bump_pulls(seat);
        return Ok(Some(PullDispatch {
            id,
            task_text: text,
            repo,
        }));
    }
    Ok(None)
}

/// The ship confirmed a dispatch started (RELAY-PULL-ACK-001): the row
/// leaves the outstanding set so the stale-reclaim never hands the same
/// task out again. Only a row still sitting at `dispatched` for that seat
/// moves — repeated acks and unknown ids are harmless no-ops.
pub(crate) fn ack_pull(c: &Connection, seat: &str, id: &str) -> Result<()> {
    let changed = c.execute(
        "UPDATE tasks SET state = 'launched'
         WHERE id = ?1 AND host = ?2 AND state = 'dispatched'",
        rusqlite::params![id, seat],
    )?;
    if changed > 0 {
        let note = serde_json::json!({ "id": id });
        store::ledger::record_event(c, seat, "agent.launched", None, Some(&note.to_string()))?;
    }
    Ok(())
}

/// Outstanding (`dispatched`, un-acked) pulls older than the horizon go
/// back to `pending-pull` — a response lost in transit or a ship that
/// died mid-exit recovers on the next heartbeat instead of stranding the
/// task forever. The ship's own id-dedupe (run-dir marker) makes a
/// re-handout start the attempt at most once. Seat-agnostic on purpose:
/// a dead ship's queue must keep draining on the live fleet's beats.
pub(crate) fn reclaim_stale_pulls(c: &Connection, now: i64) -> Result<Vec<String>> {
    let cutoff = now - PULL_RECLAIM_SECS;
    let mut stmt = c.prepare(
        "SELECT id FROM tasks
         WHERE state = 'dispatched' AND dispatched_at IS NOT NULL AND dispatched_at < ?1",
    )?;
    let stale: Vec<String> = stmt
        .query_map([cutoff], |r| r.get(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in &stale {
        c.execute(
            "UPDATE tasks SET state = 'pending-pull', dispatched_at = NULL
             WHERE id = ?1 AND state = 'dispatched'",
            [id],
        )?;
    }
    Ok(stale)
}

/// A handed-out pull-dispatch never started on the ship: `dispatched` →
/// `failed`, with the ship's reason in the event stream (the ship's agent
/// log keeps the full text). Only a row still sitting at `dispatched` for
/// that seat moves — an unknown id, another seat's task or a task that
/// already finished is left alone, so a repeated report is harmless.
pub(crate) fn fail_pull(c: &Connection, seat: &str, failure: &LaunchFailure) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let changed = c.execute(
        "UPDATE tasks SET state = 'failed', finished_at = ?2
         WHERE id = ?1 AND host = ?3 AND state = 'dispatched'",
        rusqlite::params![failure.id, now, seat],
    )?;
    if changed > 0 {
        let note = serde_json::json!({ "id": failure.id, "error": failure.error });
        store::ledger::record_event(
            c,
            seat,
            "agent.launch.failed",
            None,
            Some(&note.to_string()),
        )?;
    }
    Ok(())
}

/// Tiny unique suffix without a uuid dependency.
pub(crate) fn uuid_lite() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    format!("{n:x}")
}

/// Queue a pull-dispatch for a ship (flagship side: `fleetd relay dispatch`).
pub fn queue_pull(seat: &str, task_file: &str, repo: &str) -> Result<i64> {
    let c = db()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    c.execute(
        "INSERT INTO tasks(id,host,repo,task_file,state,created_at)
         VALUES(?1,?2,?3,?4,'pending-pull',?5)",
        rusqlite::params![
            format!("pull-{}-{now}", uuid_lite()),
            seat,
            repo,
            task_file,
            now
        ],
    )
    .with_context(|| "queue pull task")?;
    Ok(c.last_insert_rowid())
}
