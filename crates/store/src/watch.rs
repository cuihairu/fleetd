//! task_watch: per-task watchdog state (FLEETD-TASKWATCH-001, 2026-11-29).
//! One row per watched queue job — the previous repo HEAD, the running
//! no-change count, and the last notified condition. The watchdog face
//! (scheduler::watch) reads/writes this to decide STALL/BLOCKED/DEAD by
//! TRANSITION, so a stuck task announces once per episode, not every tick.

use anyhow::Result;
use rusqlite::Connection;

#[derive(Debug, Clone)]
pub struct WatchRow {
    pub job_id: String,
    pub repo: String,
    pub last_head: Option<String>,
    pub stall_count: i64,
    pub last_state: String,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Upsert the watchdog row for a job (idempotent — the submit face calls
/// this at registration, every later call keeps existing counters).
pub fn ensure(c: &Connection, job_id: &str, repo: &str) -> Result<()> {
    c.execute(
        "INSERT INTO task_watch(job_id, repo, updated_at) VALUES(?1, ?2, ?3)
         ON CONFLICT(job_id) DO NOTHING",
        rusqlite::params![job_id, repo, unix_now()],
    )?;
    Ok(())
}

pub fn get(c: &Connection, job_id: &str) -> Result<Option<WatchRow>> {
    let mut st = c.prepare(
        "SELECT job_id, repo, last_head, stall_count, last_state
         FROM task_watch WHERE job_id = ?1",
    )?;
    let mut rows = st
        .query_map([job_id], |r| {
            Ok(WatchRow {
                job_id: r.get(0)?,
                repo: r.get(1)?,
                last_head: r.get(2)?,
                stall_count: r.get(3)?,
                last_state: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows.pop())
}

/// Record the freshly observed HEAD; progress resets the stall counter and
/// returns to 'ok' (a state transition back is NOT announced — recovery is
/// visible in the ledger, silence is the right notification).
pub fn observe_head(c: &Connection, job_id: &str, head: &str) -> Result<()> {
    c.execute(
        "UPDATE task_watch
         SET last_head=?1, stall_count=0, last_state='ok', updated_at=?2
         WHERE job_id=?3",
        rusqlite::params![head, unix_now(), job_id],
    )?;
    Ok(())
}

/// Count one more no-change check; returns the new count.
pub fn bump_stall(c: &Connection, job_id: &str) -> Result<i64> {
    c.execute(
        "UPDATE task_watch
         SET stall_count=stall_count+1, updated_at=?1 WHERE job_id=?2",
        rusqlite::params![unix_now(), job_id],
    )?;
    let n: i64 = c.query_row(
        "SELECT stall_count FROM task_watch WHERE job_id=?1",
        [job_id],
        |r| r.get(0),
    )?;
    Ok(n)
}

/// Announce a condition: store it as last_state (dedupe key for the
/// transition check) and stamp the time.
pub fn mark_state(c: &Connection, job_id: &str, state: &str) -> Result<()> {
    c.execute(
        "UPDATE task_watch SET last_state=?1, updated_at=?2 WHERE job_id=?3",
        rusqlite::params![state, unix_now(), job_id],
    )?;
    Ok(())
}

pub fn delete(c: &Connection, job_id: &str) -> Result<()> {
    c.execute("DELETE FROM task_watch WHERE job_id=?1", [job_id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA busy_timeout=2000;").unwrap();
        crate::ledger::migrate(&c).unwrap();
        c
    }

    #[test]
    fn ensure_is_idempotent_and_preserves_counters() {
        let c = mem_db();
        ensure(&c, "j1", "demo").unwrap();
        bump_stall(&c, "j1").unwrap();
        bump_stall(&c, "j1").unwrap();
        ensure(&c, "j1", "demo").unwrap(); // re-register must not reset
        let row = get(&c, "j1").unwrap().unwrap();
        assert_eq!(row.stall_count, 2);
        assert_eq!(row.last_state, "ok");
        assert_eq!(row.repo, "demo");
    }

    #[test]
    fn observe_head_resets_stall_and_state() {
        let c = mem_db();
        ensure(&c, "j2", "demo").unwrap();
        bump_stall(&c, "j2").unwrap();
        mark_state(&c, "j2", "stall").unwrap();
        observe_head(&c, "j2", "abc123").unwrap();
        let row = get(&c, "j2").unwrap().unwrap();
        assert_eq!(row.last_head.as_deref(), Some("abc123"));
        assert_eq!(row.stall_count, 0);
        assert_eq!(row.last_state, "ok");
    }

    #[test]
    fn get_missing_is_none_and_delete_cleans() {
        let c = mem_db();
        assert!(get(&c, "nope").unwrap().is_none());
        ensure(&c, "j3", "r").unwrap();
        delete(&c, "j3").unwrap();
        assert!(get(&c, "j3").unwrap().is_none());
    }
}
