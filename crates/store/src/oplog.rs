//! oplog: operation log capture for the host faces (FLEETD-OPLOG-001,
//! 2026-11-29). Every `fleetd host run/ps1/shot/log/put/get` lands twice:
//! an events row (`kind="op.host.<op>"`, payload JSON in `note` — host,
//! cmd, exit, ms, output_ref) and the full output text at
//! `<oplog dir>/<event id>.log`. Big text never lives in the db; the row
//! only carries the reference, so a 10 MB tail costs the same row as a
//! one-liner. The serve face (GET /v1/oplog, GET /v1/oplog/<id>.log)
//! reads straight from here.

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

/// Root for operation log files. The ship's fleetd home (same layout the
/// shots dir and ledger live in) — NOT a host scratch: the serve face
/// serves these files, so they must live on the flagship's own disk and
/// survive reboots, which /tmp scratch does not.
///
/// `FLEETD_OPLOG_DIR` overrides the location: tests MUST set it (parallel
/// test threads share the real dir and small autoincrement ids collide,
/// which once made a suite run fail while the same test passed alone).
pub fn oplog_dir() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("FLEETD_OPLOG_DIR") {
        if !dir.is_empty() {
            return std::path::PathBuf::from(dir);
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    std::path::Path::new(&home).join(".fleetd").join("oplog")
}

/// Payload stored as JSON in the events `note` column. `cmd` is truncated
/// (full command text lives in the .log file header); `output_ref` is the
/// bare file name inside oplog_dir().
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpPayload {
    pub host: String,
    pub cmd: String,
    pub exit: i64,
    pub ms: i64,
    pub output_ref: String,
}

/// One listed operation (the serve face's JSON shape).
#[derive(Debug, Clone, Serialize)]
pub struct OpRow {
    pub id: i64,
    pub ts: i64,
    pub kind: String,
    pub host: String,
    pub cmd: String,
    pub exit: i64,
    pub ms: i64,
    pub output_ref: String,
}

/// The `cmd` copy inside the db payload stops here; the .log file keeps
/// the full command text.
const CMD_TRUNC: usize = 300;

fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Record one host operation: events row + full-output file. Returns the
/// event id. Capture failure must never fail the operation it describes —
/// callers treat Err as a warning, not a gate.
pub fn record(
    c: &Connection,
    host: &str,
    op: &str,
    cmd: &str,
    output: &str,
    exit: i64,
    ms: i64,
) -> Result<i64> {
    let kind = format!("op.host.{op}");
    // Row first (to learn the id the file will be named after), payload
    // second (once the ref is known). Same connection, two statements —
    // acceptable for a log capture: a crash between them leaves a row
    // with an empty note, not a corrupt one.
    c.execute(
        "INSERT INTO events (ts, seat, kind, note) VALUES (?1, ?2, ?3, '')",
        rusqlite::params![now_secs(), host, kind],
    )?;
    let id = c.last_insert_rowid();
    let file = format!("{id}.log");
    let dir = oplog_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("create oplog dir {}", dir.display()))?;
    let text = format!(
        "host={host} op={op} exit={exit} ms={ms} ts={}\ncmd: {cmd}\n--- output ---\n{output}",
        now_secs()
    );
    std::fs::write(dir.join(&file), text.as_bytes())
        .with_context(|| format!("write oplog {file}"))?;
    let payload = OpPayload {
        host: host.to_string(),
        cmd: cmd.chars().take(CMD_TRUNC).collect(),
        exit,
        ms,
        output_ref: file,
    };
    let note = serde_json::to_string(&payload).context("serialize op payload")?;
    c.execute(
        "UPDATE events SET note=?1 WHERE id=?2",
        rusqlite::params![note, id],
    )?;
    Ok(id)
}

/// Recent operations, newest first. Filters: host (the events seat column
/// carries the operated host), kind (exact `op.host.<op>`).
pub fn list(
    c: &Connection,
    n: u32,
    host: Option<&str>,
    kind: Option<&str>,
) -> Result<Vec<OpRow>> {
    let mut sql = String::from(
        "SELECT id, ts, kind, note FROM events
         WHERE kind LIKE 'op.host.%'",
    );
    if host.is_some() {
        sql.push_str(" AND seat = ?1");
    }
    if kind.is_some() {
        sql.push_str(&format!(" AND kind = ?{}", if host.is_some() { 2 } else { 1 }));
    }
    sql.push_str(&format!(
        " ORDER BY ts DESC, id DESC LIMIT {}",
        n.clamp(1, 500)
    ));
    let mut st = c.prepare(&sql)?;
    let map = |r: &rusqlite::Row<'_>| -> rusqlite::Result<OpRow> {
        let id: i64 = r.get(0)?;
        let ts: i64 = r.get(1)?;
        let kind: String = r.get(2)?;
        let note: String = r.get(3)?;
        let payload: OpPayload = serde_json::from_str(&note).unwrap_or(OpPayload {
            host: "-".into(),
            cmd: "-".into(),
            exit: -1,
            ms: 0,
            output_ref: String::new(),
        });
        Ok(OpRow {
            id,
            ts,
            kind,
            host: payload.host,
            cmd: payload.cmd,
            exit: payload.exit,
            ms: payload.ms,
            output_ref: payload.output_ref,
        })
    };
    let rows = match (host, kind) {
        (Some(h), Some(k)) => st.query_map(rusqlite::params![h, k], map)?,
        (Some(h), None) => st.query_map(rusqlite::params![h], map)?,
        (None, Some(k)) => st.query_map(rusqlite::params![k], map)?,
        (None, None) => st.query_map([], map)?,
    };
    Ok(rows.collect::<std::result::Result<Vec<OpRow>, _>>()?)
}

/// Full text of one operation's output. The id is an integer by
/// construction (the route parses it before calling), so the path can
/// never escape oplog_dir.
pub fn read_log(id: i64) -> Result<Option<String>> {
    let path = oplog_dir().join(format!("{id}.log"));
    match std::fs::read_to_string(&path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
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

    /// Serializes every test that touches oplog FILES: the env override is
    /// process-global, and parallel tests share autoincrement ids — without
    /// the lock, two tests can both read/write the same override dir.
    fn oplog_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Redirect oplog files into a fresh temp dir for the lock holder.
    fn redirect_oplog(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-oplog-test-{tag}-{}", now_secs()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("FLEETD_OPLOG_DIR", &dir);
        dir
    }

    #[test]
    fn record_then_list_roundtrip() {
        let _g = oplog_lock();
        let _dir = redirect_oplog("roundtrip");
        let c = mem_db();
        let id = record(&c, "imac", "run", "ver", "ok out", 0, 280).unwrap();
        let rows = list(&c, 10, None, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].kind, "op.host.run");
        assert_eq!(rows[0].host, "imac");
        assert_eq!(rows[0].cmd, "ver");
        assert_eq!(rows[0].exit, 0);
        assert_eq!(rows[0].ms, 280);
    }

    #[test]
    fn list_filters_by_host_and_kind() {
        let _g = oplog_lock();
        let _dir = redirect_oplog("filters");
        let c = mem_db();
        record(&c, "imac", "run", "a", "o", 0, 1).unwrap();
        record(&c, "dev", "ps1", "b", "o", 0, 2).unwrap();
        record(&c, "dev", "shot", "", "o", 0, 3).unwrap();
        assert_eq!(list(&c, 10, Some("dev"), None).unwrap().len(), 2);
        assert_eq!(list(&c, 10, None, Some("op.host.shot")).unwrap().len(), 1);
        assert_eq!(list(&c, 10, Some("dev"), Some("op.host.ps1")).unwrap().len(), 1);
        assert_eq!(list(&c, 10, Some("nowhere"), None).unwrap().len(), 0);
    }

    #[test]
    fn db_row_stays_tiny_for_huge_output() {
        let _g = oplog_lock();
        let _dir = redirect_oplog("big");
        // Acceptance: >10KB output -> the row carries only the reference.
        let c = mem_db();
        let big = "x".repeat(64 * 1024);
        let id = record(&c, "imac", "run", "dump", &big, 0, 5).unwrap();
        let note: String = c
            .query_row("SELECT note FROM events WHERE id=?1", [id], |r| r.get(0))
            .unwrap();
        assert!(note.len() < 1024, "payload must stay small, got {}", note.len());
        assert!(note.contains(&format!("{id}.log")));
        let text = read_log(id).unwrap().unwrap();
        // Full output text (all 64KB) plus the header block.
        assert!(text.len() >= big.len() + 32);
        assert!(text.contains(&big));
        assert!(text.contains("cmd: dump"));
    }

    #[test]
    fn read_log_missing_is_none_not_error() {
        let _g = oplog_lock();
        let _dir = redirect_oplog("missing");
        assert!(read_log(999_999_999).unwrap().is_none());
    }

    #[test]
    fn unparseable_note_degrades_without_panicking() {
        let _g = oplog_lock();
        let _dir = redirect_oplog("unparseable");
        let c = mem_db();
        c.execute(
            "INSERT INTO events (ts, seat, kind, note) VALUES (1, 'x', 'op.host.run', 'not-json')",
            [],
        )
        .unwrap();
        let rows = list(&c, 10, None, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].host, "-");
    }
}
