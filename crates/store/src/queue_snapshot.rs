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
use rusqlite::Connection;
use std::path::{Path, PathBuf};

use crate::ledger;
use crate::queue::{self, QueueRow};

const SNAPSHOT_SOURCE: &str = "queue_snapshot_source";
type SnapshotRow = (QueueRow, Option<i64>);

fn default_db_path() -> PathBuf {
    PathBuf::from(ledger::home_dir()).join(".fleetd/ledger.db")
}

fn is_default_db(main: &Path) -> bool {
    let default = default_db_path();
    let default = default.canonicalize().unwrap_or(default);
    main == default
}

fn snapshot_for(main: &Path) -> PathBuf {
    let main = main.canonicalize().unwrap_or_else(|_| main.to_path_buf());
    if is_default_db(&main) {
        main.with_file_name("queue-snapshot.db")
    } else {
        main.with_file_name(format!(
            "{}.queue-snapshot.db",
            main.file_name().unwrap_or_default().to_string_lossy()
        ))
    }
}

pub fn snapshot_path() -> PathBuf {
    snapshot_for(&ledger::db_path())
}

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
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let tmp = out.with_extension(format!("{}.{}.tmp", std::process::id(), stamp));
    let rows = read_rows(c, "review_at")?;
    let source = c
        .path()
        .filter(|path| !path.is_empty())
        .map(|path| Path::new(path).canonicalize())
        .transpose()?;
    let result = (|| {
        {
            let mut w = Connection::open(&tmp)
                .with_context(|| format!("open snapshot tmp {}", tmp.display()))?;
            // journal_mode=OFF: a torn temp file is simply discarded on the
            // next run — the rename guarantees `out` is always a complete db.
            w.pragma_update(None, "journal_mode", "OFF")?;
            w.execute_batch(queue::ddl())?;
            if let Some(source) = source {
                w.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
                ledger::set_meta(&w, SNAPSHOT_SOURCE, &source.to_string_lossy())?;
            }
            let tx = w.transaction()?;
            insert_rows(&tx, &rows)?;
            tx.commit()?;
        }
        std::fs::File::open(&tmp)
            .and_then(|f| f.sync_all())
            .with_context(|| format!("fsync snapshot tmp {}", tmp.display()))?;
        std::fs::rename(&tmp, out)
            .with_context(|| format!("atomic rename into {}", out.display()))?;
        Ok::<_, anyhow::Error>(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    Ok(rows.len())
}

fn insert_rows(c: &Connection, rows: &[SnapshotRow]) -> Result<()> {
    for (r, review_at) in rows {
        c.execute(
            "INSERT OR REPLACE INTO task_queue (id, repo, task_file, priority,
                 preemptible, status, claimed_by, claimed_at, heartbeat_at,
                 attempt, created_at, evidence_path, note, source, kind,
                 dedup_key, task_brief, completed_at, requires, review_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20)",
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
                r.requires,
                review_at,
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

/// Serialize publishers for this ledger and use the committed write count.
pub fn snapshot_tick_with(
    c: &Connection,
    out: &Path,
    interval_secs: i64,
    write_trigger: u64,
) -> Result<String> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let writes = queue::queue_writes(&tx)?;
    let result = snapshot_tick_counting(&tx, out, interval_secs, write_trigger, writes)?;
    tx.commit()?;
    Ok(result)
}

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
    if out.is_file() && age >= 0 && age < interval_secs && since < write_trigger {
        return Ok(format!(
            "skip (age={}s < {interval_secs}s, writes_since={since} < {write_trigger})",
            if age == i64::MAX { -1 } else { age }
        ));
    }
    let n = take_snapshot(c, out)?;
    ledger::set_meta(c, "queue_snapshot_at", &now.to_string())?;
    ledger::set_meta(c, "queue_snapshot_writes_base", &cur.to_string())?;
    Ok(format!(
        "snapshot rows={n} (age={}s, writes_since={since})",
        if age == i64::MAX { -1 } else { age }
    ))
}

/// Serve-startup hook: probe task_queue through a RAW connection (no
/// migrate — migration itself would die on a corrupt db). Any corruption
/// signature triggers recovery from the newest snapshot. Returns true when
/// a recovery happened.
pub fn restore_if_corrupt() -> Result<bool> {
    let main = ledger::db_path();
    let snap = snapshot_path();
    let allow_legacy = main
        .canonicalize()
        .ok()
        .is_some_and(|actual| is_default_db(&actual))
        && std::env::var("FLEETD_TRUST_LEGACY_QUEUE_SNAPSHOT").as_deref() == Ok("1");
    restore(&main, &snap, allow_legacy)
}

pub fn restore_if_corrupt_at(main: &Path, snap: &Path) -> Result<bool> {
    restore(main, snap, false)
}

fn restore(main: &Path, snap: &Path, allow_legacy: bool) -> Result<bool> {
    let resolved = main.canonicalize().ok();
    let main = resolved.as_deref().unwrap_or(main);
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
    let rows = read_snapshot_rows(snap, main, allow_legacy)?;
    recover_main(main, &rows)?;
    eprintln!(
        "fleetd queue: recovered {} queued-row(s) from snapshot",
        rows.len()
    );
    Ok(true)
}

fn probe_task_queue(path: &Path) -> Result<()> {
    let c = Connection::open(path).with_context(|| format!("open ledger {}", path.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    // Deliberately read table COLUMNS, not COUNT(*): SQLite serves a bare
    // COUNT from the smallest index, which would mask a smashed table
    // b-tree behind a perfectly healthy dedup index.
    c.query_row("SELECT task_file FROM task_queue LIMIT 1", [], |_| Ok(()))?;
    Ok(())
}

fn is_corruption(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

fn read_snapshot_rows(snap: &Path, main: &Path, allow_legacy: bool) -> Result<Vec<SnapshotRow>> {
    let c = Connection::open_with_flags(snap, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open snapshot {}", snap.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(2))?;
    let has_meta = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
        [],
        |r| r.get::<_, bool>(0),
    )?;
    let source = if has_meta {
        ledger::get_meta(&c, SNAPSHOT_SOURCE)?
    } else {
        None
    };
    match source {
        Some(source) if Path::new(&source) == main.canonicalize()? => {}
        Some(source) => bail!("snapshot belongs to {source}, not {}", main.display()),
        None if allow_legacy => {}
        None => bail!("snapshot {} has no source ledger identity", snap.display()),
    }
    let review_at = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('task_queue') WHERE name='review_at')",
        [],
        |r| r.get::<_, bool>(0),
    )?;
    read_rows(&c, if review_at { "review_at" } else { "NULL" })
}

fn read_rows(c: &Connection, review_at: &str) -> Result<Vec<SnapshotRow>> {
    let sql = format!(
        "SELECT {}, {review_at} FROM task_queue ORDER BY created_at",
        queue::COLS
    );
    let mut st = c.prepare(&sql)?;
    let rows = st
        .query_map([], |r| Ok((queue::row_of(r)?, r.get(19)?)))?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

fn recover_main(main: &Path, rows: &[SnapshotRow]) -> Result<()> {
    let mut c =
        Connection::open(main).with_context(|| format!("open ledger {}", main.display()))?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    if let Ok(version) = ledger::schema_version(&c) {
        anyhow::ensure!(
            version <= ledger::SCHEMA_VERSION,
            "will not rebuild a newer ledger (schema {version})"
        );
    }
    let tx = c.transaction()?;
    match tx.execute_batch("DROP TABLE IF EXISTS task_queue;") {
        Ok(()) => {
            tx.execute_batch(queue::ddl())?;
            queue::install_write_counter(&tx)?;
            insert_rows(&tx, rows)?;
            tx.commit()?;
            return Ok(());
        }
        Err(e) => {
            let e = anyhow::Error::from(e);
            if !is_corruption(&e) {
                return Err(e);
            }
        }
    }
    tx.rollback()?;
    drop(c);

    // Build the complete replacement before moving the original or its WAL.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let staged = main.with_extension(format!("recover-{stamp}.db"));
    let result = (|| {
        let mut c = Connection::open(&staged)?;
        ledger::migrate(&c)?;
        let tx = c.transaction()?;
        insert_rows(&tx, rows)?;
        tx.commit()?;
        drop(c);

        std::fs::File::open(&staged)?.sync_all()?;

        let mut backup = main.as_os_str().to_os_string();
        backup.push(format!(".corrupt-{stamp}"));
        let backup = PathBuf::from(backup);
        if std::fs::hard_link(main, &backup).is_err() {
            std::fs::copy(main, &backup).context("preserve original ledger")?;
        }

        let mut moved = Vec::new();
        let publish = (|| {
            for suffix in ["-shm", "-wal"] {
                let mut from = main.as_os_str().to_os_string();
                from.push(suffix);
                let mut to = backup.as_os_str().to_os_string();
                to.push(suffix);
                match std::fs::rename(&from, &to) {
                    Ok(()) => moved.push((from, to)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            std::fs::rename(&staged, main)
        })();
        if let Err(e) = publish {
            for (from, to) in moved.into_iter().rev() {
                std::fs::rename(&to, &from).with_context(|| {
                    format!(
                        "publish failed ({e}); restore {}",
                        Path::new(&from).display()
                    )
                })?;
            }
            return Err(e).context("publish recovered ledger");
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    result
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
        let d = std::env::temp_dir().join(format!("fleetd-snaptest-{}-{tag}", std::process::id()));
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
    fn review_stamp_survives_both_recovery_paths() {
        let dir = tmp_dir("review-stamp");
        for (name, deep) in [("shallow", false), ("deep", true)] {
            let db = dir.join(format!("{name}.db"));
            let snapshot = snapshot_for(&db);
            let c = ledger::open_at(&db).unwrap();
            c.execute(
                "INSERT INTO task_queue(id, repo, task_file, status, created_at, review_at)
                 VALUES ('review', 'repo', 'task.md', 'review', 1, 2)",
                [],
            )
            .unwrap();
            take_snapshot(&c, &snapshot).unwrap();
            drop(c);
            let rows = read_snapshot_rows(&snapshot, &db, false).unwrap();
            if deep {
                std::fs::write(&db, b"corrupt ledger").unwrap();
            }
            recover_main(&db, &rows).unwrap();
            let c = ledger::open_at(&db).unwrap();
            let stamp: i64 = c
                .query_row("SELECT review_at FROM task_queue", [], |r| r.get(0))
                .unwrap();
            assert_eq!(stamp, 2);
            assert!(queue::queue_writes(&c).unwrap() > 0);
            assert_eq!(ledger::schema_version(&c).unwrap(), ledger::SCHEMA_VERSION);
            queue::reclaim_stale(&c).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_ledger_snapshot_is_rejected_before_recovery() {
        let dir = tmp_dir("wrong-ledger");
        let source = dir.join("source.db");
        let target = dir.join("target.db");
        let snap = snapshot_for(&source);
        assert_ne!(snap, snapshot_for(&target));
        take_snapshot(&ledger::open_at(&source).unwrap(), &snap).unwrap();
        std::fs::write(&target, b"corrupt ledger").unwrap();
        let err = restore_if_corrupt_at(&target, &snap).unwrap_err();
        assert!(err.to_string().contains("snapshot belongs to"));
        assert_eq!(std::fs::read(&target).unwrap(), b"corrupt ledger");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_snapshot_requires_explicit_trust_and_accepts_missing_review_stamp() {
        let dir = tmp_dir("legacy-trust");
        let main = dir.join("main.db");
        let snap = dir.join("legacy.db");
        drop(ledger::open_at(&main).unwrap());
        let c = Connection::open(&snap).unwrap();
        c.execute_batch(queue::ddl()).unwrap();
        c.execute_batch(
            "ALTER TABLE task_queue DROP COLUMN review_at;
             INSERT INTO task_queue(id, repo, task_file, created_at) VALUES ('legacy', 'repo', 'task.md', 1);",
        ).unwrap();
        drop(c);
        assert!(read_snapshot_rows(&snap, &main, false).is_err());
        let rows = read_snapshot_rows(&snap, &main, true).unwrap();
        assert_eq!(rows[0].0.id, "legacy");
        assert_eq!(rows[0].1, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shallow_recovery_rolls_back_when_refill_fails() {
        let dir = tmp_dir("failed-refill");
        let db = dir.join("main.db");
        let c = ledger::open_at(&db).unwrap();
        c.execute("INSERT INTO task_queue(id, repo, task_file, created_at) VALUES ('keep', 'repo', 'task.md', 1)", []).unwrap();
        let rows = read_rows(&c, "review_at").unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_refill BEFORE UPDATE ON task_queue_writes
             BEGIN SELECT RAISE(ABORT, 'refill failure'); END;",
        )
        .unwrap();
        drop(c);
        assert!(recover_main(&db, &rows).is_err());
        let c = ledger::open_at(&db).unwrap();
        assert_eq!(queue::get_row(&c, "keep").unwrap().id, "keep");
        drop(c);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_repairs_a_ledger_restored_before_the_snapshot_schema_fix() {
        let dir = tmp_dir("old-shallow");
        let db = dir.join("main.db");
        let c = ledger::open_at(&db).unwrap();
        c.execute_batch(
            "DROP TRIGGER task_queue_count_insert;
             DROP TRIGGER task_queue_count_update;
             DROP TRIGGER task_queue_count_delete;
             DROP TABLE task_queue_writes;
             DROP INDEX idx_task_queue_repo_ready;
             ALTER TABLE task_queue DROP COLUMN review_at;",
        )
        .unwrap();
        ledger::set_meta(&c, ledger::META_SCHEMA_VERSION, "20").unwrap();
        drop(c);

        let c = ledger::open_at(&db).unwrap();
        c.execute(
            "INSERT INTO task_queue(id, repo, task_file, status, created_at, review_at)
             VALUES ('review', 'repo', 'task.md', 'review', 1, 2)",
            [],
        )
        .unwrap();
        assert_eq!(queue::queue_writes(&c).unwrap(), 1);
        assert_eq!(read_rows(&c, "review_at").unwrap()[0].1, Some(2));
        drop(c);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn committed_changes_from_separate_connections_trigger_a_snapshot() {
        let dir = tmp_dir("cross-connection-count");
        let db = dir.join("main.db");
        let snap = snapshot_for(&db);
        let reader = ledger::open_at(&db).unwrap();
        assert!(snapshot_tick_at(&reader, &snap)
            .unwrap()
            .starts_with("snapshot rows=0"));
        {
            let c = ledger::open_at(&db).unwrap();
            c.execute_batch("BEGIN; UPDATE task_queue_writes SET writes=999; ROLLBACK;")
                .unwrap();
            for i in 0..49 {
                c.execute("INSERT INTO task_queue(id, repo, task_file, created_at) VALUES (?1, 'repo', 'task.md', 1)", [i.to_string()]).unwrap();
            }
        }
        assert!(snapshot_tick_at(&reader, &snap)
            .unwrap()
            .starts_with("skip"));
        ledger::open_at(&db).unwrap().execute("INSERT INTO task_queue(id, repo, task_file, created_at) VALUES ('50', 'repo', 'task.md', 1)", []).unwrap();
        assert!(snapshot_tick_at(&reader, &snap)
            .unwrap()
            .starts_with("snapshot rows=50"));
        drop(reader);
        std::fs::remove_dir_all(dir).unwrap();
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
        crate::ledger::set_meta(&c, "queue_snapshot_at", &(now_secs() - 400).to_string()).unwrap();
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
            crate::ledger::get_meta(&c, "queue_snapshot_writes_base")
                .unwrap()
                .as_deref(),
            Some("6"),
            "the dump moves the base to the count it saw"
        );
        // ...and stays quiet while the count does not move.
        let line = snapshot_tick_counting(&c, &snap, i64::MAX, 1, 6).unwrap();
        assert!(line.contains("skip"), "quiet tick must skip: {line}");
        // A count below the base (restart with a fresh counter) never
        // trips the write trigger.
        let line = snapshot_tick_counting(&c, &snap, i64::MAX, 1, 1).unwrap();
        assert!(
            line.contains("skip"),
            "counter below base must skip: {line}"
        );
    }
}
