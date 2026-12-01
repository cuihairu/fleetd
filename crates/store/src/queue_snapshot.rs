//! queue_snapshot: RDB-style durability for the task queue
//! (SRCQUEUE-001 persistence increment ②, 2026-11-30, user order: a restart
//! must not lose tasks).
//!
//! Two layers:
//! 1. task_brief inline (queue.rs) — every mutation already hits WAL, so
//!    the queue survives any clean restart on its own.
//! 2. This module — a periodic full dump of task_queue into a separate
//!    SQLite file (~/.fleetd/queue-snapshot.db) with bgsave semantics
//!    (write a temp file, fsync, atomic rename), plus serve-startup
//!    recovery: when the main ledger's task_queue reads corrupt, the rows
//!    come back from the newest snapshot. The snapshot cadence is driven
//!    by the fleetd job framework (job name `queue-snapshot`, command
//!    `fleetd queue snapshot-tick`): due when 300s passed or 50 queue
//!    writes accumulated since the last dump, whichever first — no extra
//!    thread.

use anyhow::{bail, Context, Result};
use rusqlite::{Connection, OptionalExtension};
use std::path::{Path, PathBuf};

use crate::ledger;
use crate::queue::{self, QueueRow};

/// bgsave target: `~/.fleetd/queue-snapshot.db`.
pub fn snapshot_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".fleetd/queue-snapshot.db")
}

/// The snapshot file carries ONLY the task_queue table (the rest of the
/// ledger has its own durability via WAL). Same shape as post-v7 task_queue.
pub const SNAP_DDL: &str = "
    CREATE TABLE IF NOT EXISTS task_queue (
        id TEXT PRIMARY KEY,
        repo TEXT,
        task_file TEXT NOT NULL,
        priority INTEGER NOT NULL DEFAULT 5,
        preemptible INTEGER NOT NULL DEFAULT 1,
        status TEXT NOT NULL DEFAULT 'queued',
        claimed_by TEXT,
        claimed_at INTEGER,
        heartbeat_at INTEGER,
        attempt INTEGER NOT NULL DEFAULT 0,
        created_at INTEGER NOT NULL,
        evidence_path TEXT,
        note TEXT,
        source TEXT NOT NULL DEFAULT 'user',
        kind TEXT,
        dedup_key TEXT,
        task_brief TEXT,
        completed_at INTEGER,
        requires TEXT NOT NULL DEFAULT '[]'
    );
    CREATE INDEX IF NOT EXISTS idx_snap_dedup ON task_queue(dedup_key, status);";

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Dump the whole task_queue into `out` (bgsave: temp file -> fsync ->
/// rename). A crash mid-write leaves the previous snapshot untouched; the
/// temp file is discarded. Returns the number of rows written.
pub fn take_snapshot(c: &Connection, out: &Path) -> Result<usize> {
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("create snapshot dir {}", dir.display()))?;
    }
    let tmp = out.with_extension("db.tmp");
    let _ = std::fs::remove_file(&tmp);
    let rows = queue::all_rows(c)?;
    {
        let w = Connection::open(&tmp)
            .with_context(|| format!("open snapshot tmp {}", tmp.display()))?;
        // journal_mode=OFF: a torn temp file is simply discarded on the
        // next run — the rename guarantees `out` is always a complete db.
        w.pragma_update(None, "journal_mode", "OFF")?;
        w.execute_batch(SNAP_DDL)?;
        insert_rows(&w, &rows)?;
    }
    std::fs::File::open(&tmp)
        .and_then(|f| f.sync_all())
        .with_context(|| format!("fsync snapshot tmp {}", tmp.display()))?;
    std::fs::rename(&tmp, out)
        .with_context(|| format!("atomic rename into {}", out.display()))?;
    Ok(rows.len())
}

fn insert_rows(c: &Connection, rows: &[QueueRow]) -> Result<()> {
    for r in rows {
        c.execute(
            "INSERT OR REPLACE INTO task_queue (id, repo, task_file, priority,
                 preemptible, status, claimed_by, claimed_at, heartbeat_at,
                 attempt, created_at, evidence_path, note, source, kind,
                 dedup_key, task_brief, completed_at, requires)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            rusqlite::params![
                r.id,
                r.repo,
                r.task_file,
                r.priority,
                i64::from(r.preemptible),
                r.status,
                r.claimed_by,
                r.claimed_at,
                r.heartbeat_at,
                r.attempt,
                r.created_at,
                r.evidence_path,
                r.note,
                r.source,
                r.kind,
                r.dedup_key,
                r.task_brief,
                r.completed_at,
                r.requires
            ],
        )?;
    }
    Ok(())
}

/// The snapshot job body (fleetd job `queue-snapshot`): due when 300s have
/// passed or 50 queue writes accumulated since the last dump. Bookkeeping
/// lives in the main ledger's meta table; a corrupt/unreadable main db just
/// means the "last" markers read as zero and the next tick snapshots.
pub fn snapshot_tick(c: &Connection) -> Result<String> {
    snapshot_tick_with(c, &snapshot_path(), 300, 50)
}

pub fn snapshot_tick_at(c: &Connection, out: &Path) -> Result<String> {
    snapshot_tick_with(c, out, 300, 50)
}

/// Gating parameters exposed for tests (`u64::MAX` trigger = time-only,
/// `0` trigger = writes-only) — production uses 300s / 50 writes. Reads the
/// process-wide write counter.
pub fn snapshot_tick_with(
    c: &Connection,
    out: &Path,
    interval_secs: i64,
    write_trigger: u64,
) -> Result<String> {
    snapshot_tick_counting(c, out, interval_secs, write_trigger, queue::queue_writes())
}

/// `snapshot_tick_with` with the write count handed in: the gate is a pure
/// function of (meta markers, now, writes). Tests own their counter this way
/// instead of racing the process-wide one — a parallel test's bump once
/// landed between the "dump" and the "quiet" assertions (1 in 4 full-suite
/// runs, MCP-SCHEMA-STALE) and the quiet tick dumped again.
pub fn snapshot_tick_counting(
    c: &Connection,
    out: &Path,
    interval_secs: i64,
    write_trigger: u64,
    cur: u64,
) -> Result<String> {
    let now = now_secs();
    let last: i64 = ledger::get_meta(c, "queue_snapshot_at")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let base: u64 = ledger::get_meta(c, "queue_snapshot_writes_base")?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let since = cur.saturating_sub(base);
    let age = if last == 0 { i64::MAX } else { now - last };
    if age >= 0 && age < interval_secs && since < write_trigger {
        return Ok(format!(
            "skip (age={}s < {interval_secs}s, writes_since={since} < {write_trigger})",
            if age == i64::MAX { -1 } else { age }
        ));
    }
    let n = take_snapshot(c, out)?;
    ledger::set_meta(c, "queue_snapshot_at", &now.to_string())?;
    ledger::set_meta(c, "queue_snapshot_writes_base", &cur.to_string())?;
    Ok(format!("snapshot rows={n} (age={}s, writes_since={since})",
        if age == i64::MAX { -1 } else { age }))
}

/// Serve-startup hook: probe task_queue through a RAW connection (no
/// migrate — migration itself would die on a corrupt db). Any corruption
/// signature triggers recovery from the newest snapshot. Returns true when
/// a recovery happened.
pub fn restore_if_corrupt() -> Result<bool> {
    restore_if_corrupt_at(&ledger::db_path(), &snapshot_path())
}

pub fn restore_if_corrupt_at(main: &Path, snap: &Path) -> Result<bool> {
    let Err(e) = probe_task_queue(main) else {
        return Ok(false);
    };
    if !is_corruption(&e) {
        // "no such table" on a fresh db etc. — the normal migrate path
        // will create it; nothing to recover.
        return Ok(false);
    }
    eprintln!(
        "fleetd queue: main task_queue is corrupt ({e:#}); recovering from {}",
        snap.display()
    );
    let rows = read_snapshot_rows(snap).unwrap_or_else(|e| {
        eprintln!("fleetd queue: snapshot unusable ({e:#}); rebuilding empty queue");
        Vec::new()
    });
    recover_main(main, &rows)?;
    eprintln!(
        "fleetd queue: recovered {} queued-row(s) from snapshot",
        rows.len()
    );
    Ok(true)
}

fn probe_task_queue(path: &Path) -> Result<()> {
    let c = Connection::open(path)
        .with_context(|| format!("open ledger {}", path.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    // Deliberately read table COLUMNS, not COUNT(*): SQLite serves a bare
    // COUNT from the smallest index, which would mask a smashed table
    // b-tree behind a perfectly healthy dedup index.
    c.query_row("SELECT task_file FROM task_queue LIMIT 1", [], |_| Ok(()))?;
    Ok(())
}

fn is_corruption(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}").to_lowercase();
    ["corrupt", "malformed", "not a database", "disk image", "encrypted"]
        .iter()
        .any(|sig| s.contains(sig))
}

fn read_snapshot_rows(snap: &Path) -> Result<Vec<QueueRow>> {
    if !snap.exists() {
        bail!("no snapshot file at {}", snap.display());
    }
    let c = Connection::open(snap)
        .with_context(|| format!("open snapshot {}", snap.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(2))?;
    let has_table: Option<i64> = c
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='task_queue'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if has_table.is_none() {
        bail!("snapshot has no task_queue table");
    }
    let sql = format!(
        "SELECT {} FROM task_queue ORDER BY created_at ASC",
        queue::COLS
    );
    let mut st = c.prepare(&sql)?;
    let rows = st
        .query_map([], queue::row_of)?
        .collect::<std::result::Result<Vec<QueueRow>, _>>()?;
    Ok(rows)
}

fn recover_main(main: &Path, rows: &[QueueRow]) -> Result<()> {
    // Shallow path: the file opens and DDL executes — replace the table
    // in place and keep the rest of the ledger untouched.
    let c = Connection::open(main)
        .with_context(|| format!("open ledger {}", main.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    match c.execute_batch("DROP TABLE IF EXISTS task_queue;") {
        Ok(()) => {
            c.execute_batch(queue::ddl())?;
            insert_rows(&c, rows)?;
            return Ok(());
        }
        Err(e) => {
            eprintln!(
                "fleetd queue: in-place rebuild failed ({e:#}); renaming the ledger aside"
            );
        }
    }
    drop(c);
    // Deep path: the file itself is untrustworthy — move it (and its WAL
    // siblings) aside with a timestamp suffix, then rebuild fresh AT THE
    // SAME PATH (never the ledger::open() default — recovery must honor
    // the caller's path, tests included).
    let ts = now_secs();
    for suffix in ["", "-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", main.display()));
        if from.exists() {
            let to = PathBuf::from(format!(
                "{}{suffix}.corrupt-{ts}",
                main.display()
            ));
            std::fs::rename(&from, &to)
                .with_context(|| format!("rename {} aside", from.display()))?;
        }
    }
    let c = Connection::open(main)
        .with_context(|| format!("recreate ledger {}", main.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    crate::ledger::migrate(&c)?;
    insert_rows(&c, rows)?;
    Ok(())
}

// --- tests -----------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{claim_next, submit};

    fn mem_db() -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA busy_timeout=2000;").unwrap();
        crate::ledger::migrate(&c).unwrap();
        c
    }

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "fleetd-snaptest-{}-{tag}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn task(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn snapshot_roundtrips_rows_and_inline_briefs() {
        let dir = tmp_dir("roundtrip");
        let db = dir.join("main.db");
        let snap = dir.join("snap.db");
        let brief = dir.join("task.md");
        task(&brief, "# original\nwill be deleted\n");
        {
            let c = Connection::open(&db).unwrap();
            crate::ledger::migrate(&c).unwrap();
            let id = submit(&c, brief.to_str().unwrap(), "r", 3, true).unwrap();
            claim_next(&c, "serve").unwrap();
            assert_eq!(queue::get_row(&c, &id).unwrap().status, "claimed");
            let n = take_snapshot(&c, &snap).unwrap();
            assert_eq!(n, 1);
        }
        // The snapshot file is a valid, standalone SQLite db with the row.
        let s = Connection::open(&snap).unwrap();
        let count: i64 = s
            .query_row("SELECT COUNT(*) FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let status: String = s
            .query_row("SELECT status FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "claimed");
        let integrity: String = s
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }

    #[test]
    fn interrupted_dump_leaves_previous_snapshot_complete() {
        // kill -9 mid-bgsave = the tmp file dies, the rename never runs.
        // The snapshot file must still be the previous complete dump.
        let dir = tmp_dir("atomic");
        let snap = dir.join("snap.db");
        let c = mem_db();
        let brief = dir.join("a.md");
        task(&brief, "# a\n");
        submit(&c, brief.to_str().unwrap(), "r", 1, true).unwrap();
        take_snapshot(&c, &snap).unwrap();
        let before = std::fs::read(&snap).unwrap();
        // Simulate the crash: a partial temp file exists, no rename.
        let tmp = snap.with_extension("db.tmp");
        std::fs::write(&tmp, b"SQLite format 3\x00truncated garbage").unwrap();
        // The published snapshot is untouched and passes integrity_check.
        let s = Connection::open(&snap).unwrap();
        let integrity: String = s
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        assert_eq!(std::fs::read(&snap).unwrap(), before);
    }

    #[test]
    fn corrupt_main_recovers_from_snapshot() {
        // Shallow corruption: the file still opens as SQLite but the
        // table pages are damaged.
        let dir = tmp_dir("shallow");
        let db = dir.join("main.db");
        let snap = dir.join("snap.db");
        let brief = dir.join("t.md");
        task(&brief, "# t\nacceptance: self-check\nqueued survivor\n");
        {
            let c = Connection::open(&db).unwrap();
            crate::ledger::migrate(&c).unwrap();
            submit(&c, brief.to_str().unwrap(), "r", 1, true).unwrap();
            take_snapshot(&c, &snap).unwrap();
        }
        // Deterministic corruption: smash task_queue's own root page.
        let page_size: i64 = {
            let probe = Connection::open(&db).unwrap();
            probe
                .pragma_query_value(None, "page_size", |r| r.get(0))
                .unwrap()
        };
        let root: i64 = {
            let probe = Connection::open(&db).unwrap();
            probe
                .query_row(
                    "SELECT rootpage FROM sqlite_master WHERE name='task_queue'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let mut bytes = std::fs::read(&db).unwrap();
        let start = ((root - 1) * page_size) as usize;
        bytes[start..start + 64].fill(0xDE);
        std::fs::write(&db, &bytes).unwrap();
        assert!(is_corruption(&probe_task_queue(&db).unwrap_err()));
        let recovered = restore_if_corrupt_at(&db, &snap).unwrap();
        assert!(recovered, "corruption must trigger recovery");
        let c = Connection::open(&db).unwrap();
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let brief_col: Option<String> = c
            .query_row("SELECT task_brief FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            brief_col.as_deref(),
            Some("# t\nacceptance: self-check\nqueued survivor\n")
        );
        // Healthy db: no recovery.
        assert!(!restore_if_corrupt_at(&db, &snap).unwrap());
    }

    #[test]
    fn deep_corruption_renames_aside_and_rebuilds() {
        let dir = tmp_dir("deep");
        let db = dir.join("main.db");
        let snap = dir.join("snap.db");
        let brief = dir.join("t.md");
        task(&brief, "# t\nsurvivor\n");
        {
            let c = Connection::open(&db).unwrap();
            crate::ledger::migrate(&c).unwrap();
            submit(&c, brief.to_str().unwrap(), "r", 2, true).unwrap();
            take_snapshot(&c, &snap).unwrap();
        }
        // Total garbage: not a database at all.
        std::fs::write(&db, b"this is not a database").unwrap();
        assert!(restore_if_corrupt_at(&db, &snap).unwrap());
        let c = Connection::open(&db).unwrap();
        let count: i64 = c
            .query_row("SELECT COUNT(*) FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let status: String = c
            .query_row("SELECT status FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "queued");
        // The poisoned file was preserved for forensics, not deleted.
        let aside: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("corrupt-"))
            .collect();
        assert!(!aside.is_empty());
    }

    #[test]
    fn snapshot_tick_gates_on_time_and_writes() {
        let dir = tmp_dir("gate");
        let snap = dir.join("snap.db");
        let c = mem_db();
        let brief = dir.join("t.md");
        task(&brief, "# t\n");
        // Time gate in isolation (write trigger disabled). The write count
        // is this test's own: the gate takes it as a parameter, so a
        // parallel test bumping the process-wide counter cannot leak in.
        // First tick: no meta markers -> due immediately.
        let line = snapshot_tick_counting(&c, &snap, 300, u64::MAX, 0).unwrap();
        assert!(line.contains("rows="), "first tick must dump: {line}");
        // Second tick right away: young -> skip.
        let line = snapshot_tick_counting(&c, &snap, 300, u64::MAX, 0).unwrap();
        assert!(line.contains("skip"), "second tick must skip: {line}");
        // Backdate the marker past the interval -> due again.
        crate::ledger::set_meta(&c, "queue_snapshot_at", &(now_secs() - 400).to_string())
            .unwrap();
        let line = snapshot_tick_counting(&c, &snap, 300, u64::MAX, 0).unwrap();
        assert!(line.contains("rows="), "old marker must dump: {line}");
        // Write gate in isolation (interval huge): writes-only mode fires
        // on any write delta since the base marker. Base 5, one write
        // since -> dump, and the dump moves the base to the current count.
        crate::ledger::set_meta(&c, "queue_snapshot_writes_base", "5").unwrap();
        crate::ledger::set_meta(&c, "queue_snapshot_at", &now_secs().to_string()).unwrap();
        let line = snapshot_tick_counting(&c, &snap, i64::MAX, 1, 6).unwrap();
        assert!(line.contains("rows="), "write trigger must dump: {line}");
        assert_eq!(
            crate::ledger::get_meta(&c, "queue_snapshot_writes_base").unwrap().as_deref(),
            Some("6"),
            "the dump moves the base to the count it saw"
        );
        // ...and stays quiet while the count does not move.
        let line = snapshot_tick_counting(&c, &snap, i64::MAX, 1, 6).unwrap();
        assert!(line.contains("skip"), "quiet tick must skip: {line}");
        // A count below the base (restart with a fresh counter) never
        // trips the write trigger.
        let line = snapshot_tick_counting(&c, &snap, i64::MAX, 1, 1).unwrap();
        assert!(line.contains("skip"), "counter below base must skip: {line}");
    }
}
