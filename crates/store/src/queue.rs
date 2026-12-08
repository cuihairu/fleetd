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

/// Current task queue schema used for in-place recovery.
pub fn ddl() -> &'static str {
    "CREATE TABLE IF NOT EXISTS task_queue (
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
        requires TEXT NOT NULL DEFAULT '[]',
        review_at INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_task_queue_ready
        ON task_queue(status, priority, created_at);
    CREATE INDEX IF NOT EXISTS idx_task_queue_repo_ready
        ON task_queue(repo, status, priority, created_at);
    CREATE INDEX IF NOT EXISTS idx_task_queue_dedup
        ON task_queue(dedup_key, status);"
}
/// The seat id the flagship's serve loop claims queue jobs to before
/// dispatching them onward.
pub const DISPATCHER: &str = "serve";

// --- ci_check_pending (WEBHOOK-001 supplement, 2026-11-30): the delayed
// CI check queue. A submission arms a 1 h timer per repo; repeated
// submits debounce into one row (ON CONFLICT re-arms the timer). The
// serve tick sweeps due rows into sync_ci; `tries` bounds the 30 min
// in-progress re-arms (the design's four columns plus this counter). ---

pub fn ci_pending_ddl() -> &'static str {
    "CREATE TABLE IF NOT EXISTS ci_check_pending (
        repo TEXT PRIMARY KEY,
        due_at INTEGER NOT NULL,
        last_sha TEXT,
        updated_at INTEGER NOT NULL,
        tries INTEGER NOT NULL DEFAULT 0
    );"
}

/// Arm (or re-arm from scratch) a repo's delayed check: due_at is absolute
/// now+delay at the call site, so a debounce merge is just another arm.
pub fn ci_pending_arm(
    c: &rusqlite::Connection,
    repo: &str,
    sha: Option<&str>,
    due_at: i64,
    now: i64,
) -> Result<()> {
    c.execute(
        "INSERT INTO ci_check_pending (repo, due_at, last_sha, updated_at, tries)
         VALUES (?1, ?2, ?3, ?4, 0)
         ON CONFLICT(repo) DO UPDATE SET
             due_at=excluded.due_at, last_sha=excluded.last_sha,
             updated_at=excluded.updated_at, tries=0",
        rusqlite::params![repo, due_at, sha, now],
    )?;
    Ok(())
}

/// The tick's in-progress re-arm. Upsert, not UPDATE: the sweep deletes
/// the row before probing (consume-each-due-date-once), so the re-arm
/// must resurrect it with the bumped `tries` — the retry budget is NOT
/// reset (unlike an arm, which is a fresh submission).
pub fn ci_pending_rearm(
    c: &rusqlite::Connection,
    repo: &str,
    sha: Option<&str>,
    due_at: i64,
    now: i64,
    tries: i64,
) -> Result<()> {
    c.execute(
        "INSERT INTO ci_check_pending (repo, due_at, last_sha, updated_at, tries)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(repo) DO UPDATE SET
             due_at=excluded.due_at, last_sha=excluded.last_sha,
             updated_at=excluded.updated_at, tries=excluded.tries",
        rusqlite::params![repo, due_at, sha, now, tries],
    )?;
    Ok(())
}

/// Rows whose timer has expired, oldest first: (repo, last_sha, tries).
pub fn ci_pending_due(
    c: &rusqlite::Connection,
    now: i64,
) -> Result<Vec<(String, Option<String>, i64)>> {
    let mut st = c.prepare(
        "SELECT repo, last_sha, tries FROM ci_check_pending
         WHERE due_at <= ?1 ORDER BY due_at",
    )?;
    let out = st
        .query_map([now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(out)
}

/// Drop a repo's pending row (delete-before-probe: the sweep consumes each
/// due date exactly once; a re-arm inserts a fresh row).
pub fn ci_pending_delete(c: &rusqlite::Connection, repo: &str) -> Result<()> {
    c.execute("DELETE FROM ci_check_pending WHERE repo=?1", [repo])?;
    Ok(())
}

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
    /// Source plane (SRCQUEUE-001): user | todo | ci | security.
    pub source: String,
    /// Concrete type within the source (ci-fail, security-leak, todo-item…).
    pub kind: Option<String>,
    /// Dedup key: identical keys with an in-flight row re-submit as no-op.
    pub dedup_key: Option<String>,
    /// Inline task body (persistence increment ①): dispatch reads the row,
    /// never the external file — the path column stays as a source note.
    pub task_brief: Option<String>,
    /// Terminal timestamp: stamped when the row lands done/failed.
    pub completed_at: Option<i64>,
    /// Capability requirements parsed from the `[requires: …]` header at
    /// submit time (RES-CAPS-001): JSON string array of cap tokens. Empty
    /// = no capability gate, any host matches.
    pub requires: String,
}

pub(crate) const COLS: &str = "id, repo, task_file, priority, preemptible, status, \
                    claimed_by, claimed_at, heartbeat_at, attempt, created_at, \
                    evidence_path, note, source, kind, dedup_key, task_brief, \
                    completed_at, requires";

pub(crate) fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<QueueRow> {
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
        source: r.get(13)?,
        kind: r.get(14)?,
        dedup_key: r.get(15)?,
        task_brief: r.get(16)?,
        completed_at: r.get(17)?,
        requires: r.get(18)?,
    })
}

/// The task body a dispatch face should hand to the seat: the inline brief
/// wins (persistence increment ①). NULL/empty briefs (pre-v7 rows) fall
/// back to reading the source file path, so legacy rows whose file still
/// exists keep delivering; rows carrying a brief survive even when the
/// original file is deleted.
pub fn task_body(row: &QueueRow) -> String {
    if let Some(brief) = row.task_brief.as_deref() {
        if !brief.is_empty() {
            return brief.to_string();
        }
    }
    std::fs::read_to_string(&row.task_file).unwrap_or_default()
}

/// Count committed queue row changes across all connections and processes.
pub(crate) fn install_write_counter(c: &rusqlite::Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS task_queue_writes (
             singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
             writes INTEGER NOT NULL
         );
         INSERT OR IGNORE INTO task_queue_writes VALUES (1, 0);
         CREATE TRIGGER IF NOT EXISTS task_queue_count_insert AFTER INSERT ON task_queue
         BEGIN UPDATE task_queue_writes SET writes = writes + 1 WHERE singleton = 1; END;
         CREATE TRIGGER IF NOT EXISTS task_queue_count_update AFTER UPDATE ON task_queue
         BEGIN UPDATE task_queue_writes SET writes = writes + 1 WHERE singleton = 1; END;
         CREATE TRIGGER IF NOT EXISTS task_queue_count_delete AFTER DELETE ON task_queue
         BEGIN UPDATE task_queue_writes SET writes = writes + 1 WHERE singleton = 1; END;",
    )?;
    Ok(())
}

pub(crate) fn queue_writes(c: &rusqlite::Connection) -> Result<u64> {
    Ok(c.query_row("SELECT writes FROM task_queue_writes WHERE singleton = 1", [], |r| r.get(0))?)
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

/// Wall-clock seconds for CLI faces (the archive tick's cutoff base).
pub fn now_secs_pub() -> i64 {
    now_secs()
}

/// The archive table listing face (`queue list --archive`): optional
/// repo / source filters and a `--since YYYY-MM-DD` lower bound on the
/// terminal date, newest first.
pub fn archive_rows(
    c: &rusqlite::Connection,
    repo: Option<&str>,
    source: Option<&str>,
    since: Option<&str>,
    limit: u32,
) -> Result<Vec<QueueRow>> {
    let mut sql = format!("SELECT {COLS} FROM task_archive WHERE 1=1");
    if repo.is_some() {
        sql.push_str(" AND repo=?1");
    }
    if source.is_some() {
        sql.push_str(&format!(
            " AND source=?{}",
            if repo.is_some() { 2 } else { 1 }
        ));
    }
    if since.is_some() {
        let n = match (repo.is_some(), source.is_some()) {
            (true, true) => 3,
            (true, false) | (false, true) => 2,
            (false, false) => 1,
        };
        // completed_at is an epoch second; the date compares via strftime.
        sql.push_str(&format!(
            " AND strftime('%Y-%m-%d', completed_at, 'unixepoch', 'localtime') >= ?{n}"
        ));
    }
    sql.push_str(&format!(" ORDER BY completed_at DESC LIMIT {limit}"));
    let mut st = c.prepare(&sql)?;
    let params: Vec<Box<dyn rusqlite::ToSql>> = [
        repo.map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        source.map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
        since.map(|s| Box::new(s) as Box<dyn rusqlite::ToSql>),
    ]
    .into_iter()
    .flatten()
    .collect();
    let refs: Vec<&dyn rusqlite::ToSql> = params.iter().map(|b| b.as_ref()).collect();
    let rows = st
        .query_map(refs.as_slice(), row_of)?
        .collect::<std::result::Result<Vec<QueueRow>, _>>()?;
    Ok(rows)
}

/// Submit options for the four-source plane (SRCQUEUE-001). `source` is
/// user|todo|ci|security; `kind` names the concrete type; `dedup_key`
/// makes identical in-flight submissions collapse into the first row.
pub struct SubmitOpts<'a> {
    pub task_file: &'a str,
    pub repo: &'a str,
    pub priority: i64,
    pub preemptible: bool,
    pub source: &'a str,
    pub kind: Option<&'a str>,
    pub dedup_key: Option<&'a str>,
    /// Inline body override (security events carry no file). When None
    /// the body is read from `task_file`; either way the path column keeps
    /// its role as a source note only.
    pub body: Option<&'a str>,
    /// Initial note (e.g. the security source's triage marker).
    pub note: Option<&'a str>,
}

/// Enqueue a task file (user source — the original face). Always succeeds —
/// the queue absorbs fleet saturation by design (user 2026-11-29 ①:
/// "fails because the fleet is full" is the bug being fixed). Priority clamps into 0..=9 (0
/// highest). The task body is copied into the row (task_brief) at submit
/// time; the file path stays as a source note only.
pub fn submit(
    c: &rusqlite::Connection,
    task_file: &str,
    repo: &str,
    priority: i64,
    preemptible: bool,
) -> Result<String> {
    submit_with(
        c,
        SubmitOpts {
            task_file,
            repo,
            priority,
            preemptible,
            source: "user",
            kind: None,
            dedup_key: None,
            body: None,
            note: None,
        },
    )
}

/// Source-aware submit. When a row with the same dedup_key is already
/// queued/claimed/delivered/review, nothing new is enqueued and the existing
/// id comes back (SRCQUEUE-001 dedup rule). review counts as in-flight: the
/// verdict is still pending, and stale reviews are requeued by reclaim so a
/// parked review cannot block a recurring source forever. done/failed rows
/// do NOT block a re-submit, so recurring sources can re-fire after a
/// terminal state.
///
/// The dedup SELECT and the INSERT are one atomic step (BEGIN IMMEDIATE
/// takes the write lock up front): without it two concurrent submits with
/// the same dedup_key could both see "no row" and both INSERT.
pub fn submit_with(c: &rusqlite::Connection, opts: SubmitOpts<'_>) -> Result<String> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let out = submit_with_locked(c, opts);
    match out {
        Ok(id) => {
            c.execute_batch("COMMIT")?;
            Ok(id)
        }
        Err(e) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// submit_with body, called with the write lock already held.
fn submit_with_locked(c: &rusqlite::Connection, opts: SubmitOpts<'_>) -> Result<String> {
    if let Some(key) = opts.dedup_key {
        let existing: Option<String> = c
            .query_row(
                "SELECT id FROM task_queue
                 WHERE dedup_key=?1 AND status IN ('queued','claimed','delivered','review')
                 LIMIT 1",
                rusqlite::params![key],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(id);
        }
    }
    let body = match opts.body {
        Some(b) => b.to_string(),
        None => std::fs::read_to_string(opts.task_file).unwrap_or_default(),
    };
    // RES-CAPS-001: capability requirements declared in the task header
    // (`[requires: android-real, ios-sign]`) are parsed once, at submit,
    // and stored — dispatch re-reads the row, never the file. No header =
    // empty list = no capability gate (legacy shape keeps flowing).
    let requires = fleetd_core::queue::caps_list_json(&fleetd_core::queue::parse_requires(&body));
    let ts = now_secs();
    let mut id = q::job_id(ts, opts.repo);
    // Same second+repo twice: append a counter suffix instead of dying
    // on the PRIMARY KEY (submit never fails on the face).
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
             status, attempt, created_at, source, kind, dedup_key, task_brief,
             note, requires)
         VALUES (?1, ?2, ?3, ?4, ?5, 'queued', 0, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        rusqlite::params![
            id,
            opts.repo,
            opts.task_file,
            q::clamp_priority(opts.priority),
            i64::from(opts.preemptible),
            ts,
            opts.source,
            opts.kind,
            opts.dedup_key,
            body,
            opts.note,
            requires
        ],
    )?;
    Ok(id)
}

/// Atomic claim. The conditional UPDATE is the whole exclusivity story:
/// exactly one of N concurrent claimers gets rows==1. `rows==0` means the
/// head job moved under someone else — we re-read candidates until the
/// queue is empty or one claim lands. Candidate order applies starvation
/// aging (SRCQUEUE-001): effective_priority halves every 2h of waiting,
/// and ties fall back to created_at ASC so the longer-waiting job wins.
/// The claim face for a seat (CLAIM-REPO-001, tightened by
/// QUEUE-CLAIM-ORDER-001): candidates come only from rows whose `repo`
/// matches the seat name — a seat working in `~/workspaces/<seat>` can
/// only ever work its own repo, so a seat can never silently consume
/// another repo's job (the falcon incident, 2026-12-01/02: `queue claim
/// falcon` popped kode and seep ci-fail rows and burned their attempts).
/// The old global fallback for empty own-repo queues is gone: foreign
/// work belongs to the dispatcher's routing face, not to whoever happened
/// to be idle.
pub fn claim_next(c: &rusqlite::Connection, seat: &str) -> Result<Option<QueueRow>> {
    claim_next_excluding(c, seat, &[])
}

/// QUEUE-CAPS-HEAD-001: the dispatcher drain loop needs to hold back the
/// jobs it already judged capability-blocked this tick (released back to
/// queued). Without the exclusion the walk hands the same just-released
/// head straight back — the tick spins on it (the 2026-11-30 livelock),
/// which is exactly why one blocked head used to pause the whole drain.
/// The exclusion is caller-owned and dies with the tick: next tick the
/// head is offered again and dispatches as soon as its capability
/// registers.
pub fn claim_next_excluding(
    c: &rusqlite::Connection,
    seat: &str,
    skip: &[String],
) -> Result<Option<QueueRow>> {
    // "serve" is the dispatcher: it routes to arbitrary hosts by design.
    if seat == DISPATCHER {
        return claim_next_global(c, seat, skip);
    }
    // QUEUE-CLAIM-ORDER-001: a bound seat's workspace IS its name
    // (~/workspaces/<seat>) — another repo's job is unworkable there and
    // the old global fallback let seats silently consume it (the falcon
    // incident). The global face is the dispatcher's alone.
    claim_next_where(c, seat, Some(seat), &[])
}

/// The dispatcher face: candidates from the whole queue. Sole owner of the
/// global scan since QUEUE-CLAIM-ORDER-001 removed the seat fallback.
fn claim_next_global(
    c: &rusqlite::Connection,
    seat: &str,
    skip: &[String],
) -> Result<Option<QueueRow>> {
    claim_next_where(c, seat, None, skip)
}

/// Shared claim walk: `repo_filter = Some(r)` restricts candidates to that
/// repo; `None` = the whole queue. The WINDOW itself is ranked by the
/// starvation aging rule (QUEUE-CLAIM-ORDER-001): an unordered LIMIT 64
/// silently dropped the best candidates once the backlog passed 64, so a
/// 24h-waited job starved behind a flood of fresh ones. The SQL expression
/// mirrors core::effective_priority — priority minus half a level per
/// full 2h waited, floored, clamped at 0 (integer `(s+1)/2 == ceil(s/2)`;
/// verified equivalent to the float floor in the claim-order test) — with
/// created_at ASC tie-break. `skip` drops ids from the window entirely
/// (dispatcher drain's per-tick caps exclusions).
fn claim_next_where(
    c: &rusqlite::Connection,
    seat: &str,
    repo_filter: Option<&str>,
    skip: &[String],
) -> Result<Option<QueueRow>> {
    let now = now_secs();
    for _ in 0..32 {
        let mut sql = format!(
            "SELECT id FROM task_queue
             WHERE status='queued' AND (?1 IS NULL OR repo=?1)"
        );
        if !skip.is_empty() {
            let placeholders: Vec<String> =
                (0..skip.len()).map(|i| format!("?{}", i + 2)).collect();
            sql.push_str(&format!(" AND id NOT IN ({})", placeholders.join(", ")));
        }
        sql.push_str(&format!(
            " ORDER BY MAX(0, priority - ((({now} - created_at)/7200 + 1) / 2)) ASC,
             created_at ASC
             LIMIT 64"
        ));
        let candidates: Vec<String> = {
            let mut st = c.prepare(&sql)?;
            let out = st
                .query_map(
                    rusqlite::params_from_iter(
                        std::iter::once(repo_filter)
                            .chain(skip.iter().map(|s| Some(s.as_str()))),
                    ),
                    |r| r.get::<_, String>(0),
                )?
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
    // The seat-local mirror stays alive on the same beat (TRAY-HEALTH-001).
    crate::seatqueue::heartbeat(c, seat)?;
    Ok(rows == 1)
}

/// DEAD-SEAT-001: a seat whose tmux session vanished can never finish the
/// work it holds — waiting for the 45min heartbeat timeout just idles the
/// slot. Requeue the seat's claimed/delivered jobs (attempt+1, same
/// dead-letter cap) so they re-dispatch immediately.
///
/// Safety rails against killing live remote work: a seat only requeues
/// when it is in `known_local` (a previous tmux snapshot — seats this
/// flagship has actually hosted) AND absent from `live_seats` (the
/// current snapshot). Seats never hosted locally (remote workers) are
/// never judged; the caller skips the whole sweep when tmux itself is
/// unavailable (`tmux ls` failure must not read as "every seat gone").
/// Returns (requeued, dead-lettered) job ids; the caller raises the
/// `seat.dead` alerts.
pub fn reclaim_dead_seats(
    c: &rusqlite::Connection,
    live_seats: &[String],
    known_local: &[String],
) -> Result<(Vec<String>, Vec<String>)> {
    let busy: Vec<(String, String, i64)> = {
        let mut st = c.prepare(
            "SELECT id, claimed_by, attempt FROM task_queue
             WHERE status IN ('claimed','delivered') AND claimed_by IS NOT NULL",
        )?;
        let out = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<(String, String, i64)>, _>>()?;
        out
    };
    let mut requeued = Vec::new();
    let mut dead = Vec::new();
    for (id, seat, attempt) in busy {
        if !known_local.iter().any(|s| s == &seat) || live_seats.iter().any(|s| s == &seat) {
            continue;
        }
        crate::seatqueue::finish_task(c, &id, "expired")?;
        let next = attempt + 1;
        if q::dead_letter(next) {
            c.execute(
                "UPDATE task_queue SET status='failed', attempt=?1,
                     claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                     completed_at=?2, note='dead letter: seat tmux session gone'
                 WHERE id=?3",
                rusqlite::params![next, now_secs(), id],
            )?;
            dead.push(id);
        } else {
            c.execute(
                "UPDATE task_queue SET status='queued', attempt=?1,
                     claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                     note='reclaimed: seat tmux session gone'
                 WHERE id=?2",
                rusqlite::params![next, id],
            )?;
            requeued.push(id);
        }
    }
    Ok((requeued, dead))
}

/// The dispatcher marked a claimed job as handed to its seat. The seat name
/// becomes the claim owner so the seat's stop-hook heartbeats (and its
/// eventual queue done) match the claimed_by column — "serve" only brokers
/// the handoff, it never owns the work (2026-11-29 heartbeat-fix: jobs were
/// dying because heartbeat(seat) never matched claimed_by="serve").
pub fn mark_delivered(c: &rusqlite::Connection, id: &str, seat: &str) -> Result<()> {
    // Clear the note: it records why the row was NOT progressing (a park
    // reason from release_waiting, a requeue reason, a triage marker). Once
    // the dispatcher hands the row to a seat it IS progressing, so the old
    // reason is resolved. Leaving it behind made a delivered-and-reviewing
    // ticket still read "waiting: local stream seat unavailable" (observed
    // 2026-12-08 on 24 rows), which is indistinguishable from a live park
    // and defeats the whole point of splitting the park reasons.
    c.execute(
        "UPDATE task_queue SET status='delivered', claimed_by=?2,
             heartbeat_at=?3, note=NULL
         WHERE id=?1 AND status IN ('claimed','delivered')",
        rusqlite::params![id, seat, now_secs()],
    )?;
    // Pull semantics (TRAY-HEALTH-001): the handoff IS the local pull — the
    // seat now holds the task as `pending` until its first progress report.
    crate::seatqueue::pull_pending(c, seat, id)?;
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
    crate::seatqueue::heartbeat(c, seat)?;
    Ok(rows)
}

/// QUEUE-EDIT-001: reprioritise one job in place.
///
/// The queue had no priority edit face — the only way to raise urgency was to
/// `fail` the job and resubmit, which burned its attempt counter and dropped
/// the claim/heartbeat/evidence audit trail. Editing instead keeps all of it.
///
/// Aging stays honest (QUEUE-CLAIM-ORDER-001): `created_at` is never reset, so
/// the starvation relief keeps ticking off the true waiting time. A job pushed
/// to the back of the line is still promoted once a flood outruns it — that is
/// the aging rule doing its job, not a bug this call has to paper over.
///
/// Only non-terminal rows accept an edit. Terminal statuses (`done`/`failed`/
/// `skipped`) are an error, not a silent no-op: `claim_next` selects only
/// `status='queued'`, so a priority change there would be invisible to any
/// claim, and silently accepting it would let an operator believe a dead job
/// moved. `--force` at the CLI only skips that pre-check; this guard stays
/// authoritative.
pub fn set_priority(
    c: &rusqlite::Connection,
    id: &str,
    priority: i64,
) -> Result<QueueRow> {
    let row = get_row(c, id)?;
    const EDITABLE: [&str; 4] = ["queued", "claimed", "delivered", "review"];
    anyhow::ensure!(
        EDITABLE.contains(&row.status.as_str()),
        "job {id} is {st}: priority is only editable while the job is live \
         (status queued|claimed|delivered|review)",
        st = row.status
    );
    let clamped = q::clamp_priority(priority);
    c.execute(
        "UPDATE task_queue SET priority=?1 WHERE id=?2",
        rusqlite::params![clamped, id],
    )?;
    Ok(get_row(c, id)?)
}

/// QUEUE-EDIT-001: rewrite a job's task body in place.
///
/// The body is frozen at submit time (`task_brief`), so an operator who filed a
/// task with the wrong acceptance criteria — or who learned something about
/// the work while it queued — had no way to amend it; the only escape was
/// `fail` + resubmit (which loses the audit trail, see set_priority).
///
/// Re-parsing `[requires: …]` here is load-bearing, not cosmetic: the
/// capability gate (RES-CAPS-001) was read once at submit. A body edit that
/// drops a cap must release the hold, and one that adds a cap must take it.
pub fn set_task_body(
    c: &rusqlite::Connection,
    id: &str,
    body: Option<&str>,
) -> Result<QueueRow> {
    let row = get_row(c, id)?;
    const EDITABLE: [&str; 4] = ["queued", "claimed", "delivered", "review"];
    anyhow::ensure!(
        EDITABLE.contains(&row.status.as_str()),
        "job {id} is {st}: the task body is only editable while the job is live \
         (status queued|claimed|delivered|review)",
        st = row.status
    );
    let new_body = match body {
        Some(b) if !b.trim().is_empty() => b.to_string(),
        _ => return Ok(row),
    };
    let requires =
        fleetd_core::queue::caps_list_json(&fleetd_core::queue::parse_requires(&new_body));
    c.execute(
        "UPDATE task_queue SET task_brief=?1, requires=?2 WHERE id=?3",
        rusqlite::params![new_body, requires, id],
    )?;
    Ok(get_row(c, id)?)
}

/// A dispatch failure requeues the job (attempt+1, dead-letters at the
/// attempt cap). Only the dispatcher requeues — seats fail via fail().
pub fn requeue_after_failure(c: &rusqlite::Connection, id: &str, reason: &str) -> Result<()> {
    let row = get_row(c, id)?;
    let attempt = row.attempt + 1;
    if q::dead_letter(attempt) {
        c.execute(
            "UPDATE task_queue SET status='failed', attempt=?1,
                 completed_at=?2, note='dead letter: ' || ?3
             WHERE id=?4",
            rusqlite::params![attempt, now_secs(), reason, id],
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

/// QUEUE-002 tier 2: settle a preempted claim for resume. The seat's tmux
/// session was interrupted (Esc) but survives; the job goes back to queued
/// with attempt+1 (dead-lettering at the cap like any other reclaim) so the
/// drain re-dispatches it once a slot frees. Returns false when the job is
/// not running anymore — a double preempt or an already-settled job is a
/// no-op, never an error.
pub fn preempt_release(c: &rusqlite::Connection, id: &str, reason: &str) -> Result<bool> {
    let running = c
        .query_row(
            "SELECT 1 FROM task_queue WHERE id=?1 AND status IN ('claimed','delivered')",
            [id],
            |_| Ok(()),
        )
        .is_ok();
    if !running {
        return Ok(false);
    }
    requeue_after_failure(c, id, reason)?;
    crate::seatqueue::finish_task(c, id, "preempted")?;
    Ok(true)
}

/// QUEUE-002 tier 3: settle a killed claim. The seat's process was
/// interrupted hard (C-c); the job fails outright (emergency semantics)
/// with the attempt counter moved so a kill is never free. Same no-op
/// contract as [`preempt_release`].
pub fn preempt_kill(c: &rusqlite::Connection, id: &str, reason: &str) -> Result<bool> {
    let attempt: Option<i64> = c
        .query_row(
            "SELECT attempt FROM task_queue
             WHERE id=?1 AND status IN ('claimed','delivered')",
            [id],
            |r| r.get(0),
        )
        .ok();
    let Some(attempt) = attempt else {
        return Ok(false);
    };
    c.execute(
        "UPDATE task_queue SET status='failed', attempt=?1,
             claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
             completed_at=?2, note=?3
         WHERE id=?4",
        rusqlite::params![attempt + 1, now_secs(), reason, id],
    )?;
    crate::seatqueue::finish_task(c, id, "killed")?;
    Ok(true)
}

/// Requeue claims from dead seats (heartbeat older than the timeout,
/// claimed/delivered only — jobs already in review wait on the
/// orchestrator, not a live seat). Returns (requeued_ids, dead_lettered).
pub fn reclaim_stale(c: &rusqlite::Connection) -> Result<(Vec<String>, Vec<String>)> {
    // TRAY-HEALTH-001: the eta-driven sweep goes first — per-task 2x eta
    // horizon, tighter than the fixed backstop below for tasks whose seat
    // advertised a short eta. Requeues land in the same (requeued, dead)
    // lists so the caller's logging covers both sweeps.
    let mut requeued = Vec::new();
    let mut dead = Vec::new();
    let (eta_requeued, _) = crate::seatqueue::expire_stale(c)?;
    requeued.extend(eta_requeued);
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
    for (id, attempt) in stale {
        // The mirror row goes with the claim (the seat no longer holds it).
        crate::seatqueue::finish_task(c, &id, "expired")?;
        let next = attempt + 1;
        if q::dead_letter(next) {
            c.execute(
                "UPDATE task_queue SET status='failed', attempt=?1,
                     completed_at=?2, note='dead letter: heartbeat timeout'
                 WHERE id=?3",
                rusqlite::params![next, now_secs(), id],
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
    // REVIEW-STALE-001: a parked verdict nobody passed within 24h is a
    // lost review, not a pending one. Requeue it (attempt+1, same
    // dead-letter cap) so the job gets another run and its dedup key
    // unblocks (review blocks re-submits — a stuck review would freeze
    // its recurring source too). Legacy rows predate the review_at stamp
    // and fall back to claimed_at.
    let stale_review: Vec<(String, i64)> = {
        let mut st = c.prepare(
            "SELECT id, attempt FROM task_queue
             WHERE status='review'
               AND COALESCE(review_at, claimed_at, created_at) < ?1",
        )?;
        let out = st
            .query_map([now - q::REVIEW_STALE_SECS], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<(String, i64)>, _>>()?;
        out
    };
    for (id, attempt) in stale_review {
        let next = attempt + 1;
        if q::dead_letter(next) {
            c.execute(
                "UPDATE task_queue SET status='failed', attempt=?1,
                     completed_at=?2, note='dead letter: review-stale reclaim'
                 WHERE id=?3",
                rusqlite::params![next, now_secs(), id],
            )?;
            dead.push(id);
        } else {
            c.execute(
                "UPDATE task_queue SET status='queued', attempt=?1,
                     claimed_by=NULL, claimed_at=NULL, heartbeat_at=NULL,
                     review_at=NULL, note='review-stale reclaim'
                 WHERE id=?2",
                rusqlite::params![next, id],
            )?;
            requeued.push(id);
        }
    }
    Ok((requeued, dead))
}

/// GATE-EVIDENCE-001: evidence must be verifiable before anything closes.
/// Three accepted shapes: an existing readable local file or directory, an
/// explicit http(s):// reference, or an scp-style `<host>:<path>`
/// cross-machine reference (single-letter "host" = a Windows drive letter,
/// so `C:\...` stays a local path). A bare path that resolves to nothing
/// cannot close a job — "no evidence, no done" extends to evidence that
/// does not exist. Both closing faces use this: request_done at hand-off
/// and review/ledger review_pass at verdict time (a file deleted between
/// the two is caught at the verdict).
pub fn validate_evidence_reference(evidence: &str) -> Result<()> {
    let e = evidence.trim();
    if e.is_empty() {
        bail!("no evidence, no done (GATE-001 safe gate)");
    }
    if e.starts_with("http://") || e.starts_with("https://") {
        return Ok(());
    }
    if let Some((host, path)) = e.split_once(':') {
        let cross_machine = host.len() > 1
            && !host.contains('/')
            && !host.contains('\\')
            && !path.is_empty();
        if cross_machine {
            return Ok(());
        }
    }
    let md = std::fs::metadata(e)
        .with_context(|| format!("evidence missing or unreadable: {e}"))?;
    if md.is_dir() {
        return Ok(());
    }
    std::fs::File::open(e).with_context(|| format!("evidence not readable: {e}"))?;
    Ok(())
}

/// A seat reports completion. GATE linkage (user ③: done must be marked explicitly,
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
    // GATE-EVIDENCE-001: the path itself is verified here — a reference to
    // nothing cannot hand off.
    validate_evidence_reference(evidence)?;
    let text = task_body(&row);
    let spec = TaskSpec::from_task_text(&text);
    match gate(Verdict::Completed, &spec) {
        GateDecision::DirectDone => {
            // GATE-STATE-RACE-001: the UPDATE re-checks the state this
            // decision was made on. A heartbeat reclaim (or any closer)
            // between the read above and this write must surface as a
            // conflict, never overwrite the newer state.
            let n = c.execute(
                "UPDATE task_queue SET status='done', evidence_path=?1,
                     completed_at=?2, note='direct_done'
                 WHERE id=?3 AND status IN ('claimed','delivered')",
                rusqlite::params![evidence, now_secs(), id],
            )?;
            if n == 0 {
                bail!(
                    "state conflict: job {id} left {} before the done landed; the stale verdict is refused",
                    row.status
                );
            }
            // The local mirror settles only here — report_done on the
            // global queue is what "done" means for the seat's row too.
            crate::seatqueue::finish_task(c, id, "done")?;
            Ok(DoneOutcome::DirectDone)
        }
        GateDecision::EnterReview => {
            // review_at feeds the stale-review reclaim sweep
            // (REVIEW-STALE-001); legacy rows have NULL and fall back to
            // claimed_at there.
            // GATE-STATE-RACE-001: same CAS guard — a row reclaimed out
            // from under this verdict must not be re-parked into review
            // by a stale hand-off.
            let n = c.execute(
                "UPDATE task_queue SET status='review', evidence_path=?1,
                     review_at=?2
                 WHERE id=?3 AND status IN ('claimed','delivered')",
                rusqlite::params![evidence, now_secs(), id],
            )?;
            if n == 0 {
                bail!(
                    "state conflict: job {id} left {} before the review hand-off; the stale verdict is refused",
                    row.status
                );
            }
            // In review the seat no longer holds the work — the mirror
            // leaves the active set (done lands when review passes).
            crate::seatqueue::finish_task(c, id, "done")?;
            Ok(DoneOutcome::Review)
        }
        GateDecision::Reject => {
            // Unreachable for a Completed verdict, but refuse loudly rather
            // than inventing a weaker gate if gate() semantics evolve.
            bail!("gate rejected a completed verdict for {id}")
        }
    }
}

/// DISPATCH→GATE linkage (GATE-QUEUE-E2E-001): the queue's dispatch writes
/// the brief to `<fleetd-home>/queue/<id>.md` and dispatches exactly that
/// path as the tag — a gate verdict on such a tag maps back to its job id.
/// Structural match (a `queue` dir inside a `.fleetd` dir) so scratch-home
/// rigs resolve the same way the real one does.
pub fn id_from_gate_tag(tag: &str) -> Option<String> {
    let p = std::path::Path::new(tag.trim());
    let parent = p.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) != Some("queue") {
        return None;
    }
    if parent.parent()?.file_name().and_then(|n| n.to_str()) != Some(".fleetd") {
        return None;
    }
    let name = p.file_name()?.to_str()?;
    let id = name.strip_suffix(".md")?;
    (!id.is_empty()).then(|| id.to_string())
}

/// The gate pass mirrors onto the queue row (GATE-QUEUE-E2E-001): the
/// checker's pass on the dispatch closes the job — evidence = the gate's
/// own reference, note carries the dispatch id so the attempt stays
/// traceable. Claimed/delivered rows only: rows handed to the queue's own
/// review flow (status='review') belong to `review()`, and a settled row
/// is nobody's to close twice.
pub fn gate_pass(c: &rusqlite::Connection, id: &str, dispatch_id: i64, evidence: &str) -> Result<()> {
    let n = c.execute(
        "UPDATE task_queue SET status='done', evidence_path=?1, completed_at=?2,
             note=?3 WHERE id=?4 AND status IN ('claimed','delivered')",
        rusqlite::params![
            evidence,
            now_secs(),
            format!("gate pass (dispatch {dispatch_id})"),
            id
        ],
    )?;
    if n > 0 {
        crate::seatqueue::finish_task(c, id, "done")?;
    }
    Ok(())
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
        // GATE-EVIDENCE-001: re-verify at verdict time — evidence that
        // existed at hand-off but vanished since cannot close the job.
        validate_evidence_reference(row.evidence_path.as_deref().unwrap_or(""))?;
        // GATE-STATE-RACE-001: re-check 'review' in the UPDATE itself —
        // the review-stale sweep may have requeued the row between the
        // read above and this write; the stale pass must be a conflict,
        // not a silent overwrite of the reclaim result.
        let n = c.execute(
            "UPDATE task_queue SET status='done', completed_at=?1, note=?2
             WHERE id=?3 AND status='review'",
            rusqlite::params![now_secs(), note.unwrap_or("review passed"), id],
        )?;
        if n == 0 {
            bail!("state conflict: job {id} left review before the verdict landed; the stale pass is refused");
        }
        crate::seatqueue::finish_task(c, id, "done")?;
    } else {
        let reason = note.unwrap_or("review failed");
        let n = c.execute(
            "UPDATE task_queue SET status='failed', completed_at=?1, note=?2
             WHERE id=?3 AND status='review'",
            rusqlite::params![now_secs(), reason, id],
        )?;
        if n == 0 {
            bail!("state conflict: job {id} left review before the verdict landed; the stale rejection is refused");
        }
        crate::seatqueue::finish_task(c, id, "expired")?;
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
    // GATE-STATE-RACE-001: ownership alone is not authority — a row
    // parked in review belongs to the orchestrator's verdict, not the
    // seat anymore (request_done keeps claimed_by through the hand-off).
    // The guarded UPDATE refuses the stale failure instead of silently
    // overwriting the parked verdict and its evidence.
    let n = c.execute(
        "UPDATE task_queue SET status='failed', completed_at=?1, note=?2
         WHERE id=?3 AND status IN ('claimed','delivered')",
        rusqlite::params![now_secs(), reason, id],
    )?;
    if n == 0 {
        bail!(
            "state conflict: job {id} is in '{}' — past the seat's hands; the stale failure is refused",
            row.status
        );
    }
    crate::seatqueue::finish_task(c, id, "expired")?;
    Ok(())
}

/// Dispatcher-side skip: the source adapter re-checked the item at dispatch
/// time and it no longer applies (SRCQUEUE-001 todo rule — already checked
/// off or blocked). Terminal, excluded from active counts and reclaim.
pub fn mark_skipped(c: &rusqlite::Connection, id: &str, note: &str) -> Result<()> {
    c.execute(
        "UPDATE task_queue SET status='skipped', completed_at=?1, note=?2
         WHERE id=?3 AND status IN ('queued','claimed','delivered')",
        rusqlite::params![now_secs(), note, id],
    )?;
    Ok(())
}

/// Put a claimed job back to queued with a note, WITHOUT attempt++
/// (RES-CAPS-001): a capability-waiting job is not a failure — it must
/// never dead-letter. It simply waits until the fleet's registered caps
/// can cover its `[requires: …]` declaration.
pub fn release_waiting(c: &rusqlite::Connection, id: &str, note: &str) -> Result<()> {
    c.execute(
        "UPDATE task_queue SET status='queued', claimed_by=NULL, claimed_at=NULL,
             heartbeat_at=NULL, note=?1
         WHERE id=?2 AND status='claimed'",
        rusqlite::params![note, id],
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

/// Active (claimed + delivered) job count — the capacity guard the serve
/// loop checks before dispatching. 'review' is parked (awaiting a verdict),
/// not in-flight, and does not consume a slot.
pub fn active_count(c: &rusqlite::Connection) -> Result<i64> {
    // Only in-flight executions consume capacity. 'review' is a parked
    // verdict, not a running worker: counting it made 33 parked review rows
    // fill every slot (running >= slots), so queue_tick's drain loop never
    // entered and 20 queued jobs sat unclaimed forever (2026-12-02).
    c.query_row(
        "SELECT COUNT(*) FROM task_queue
         WHERE status IN ('claimed','delivered')",
        [],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

// --- dispatch drain (UPDATE-DRAIN-001, 2026-12-03 user order) -----------
//
// `update --drain` pauses the dispatcher so an upgrade can land between
// jobs: the flag lives in the meta plane (one writer, every reader sees it
// on its next open — queue_tick re-opens every 5 s), submissions still
// stage (queued, never claimed), and a serve restart clears it (dispatch
// resumes). In-flight jobs keep running — drain never touches seat
// processes.

/// Meta key holding the drain-start timestamp; absent = not draining.
pub const META_DISPATCH_DRAIN: &str = "dispatch_drain";

/// The drain-start timestamp when a drain is active, None otherwise.
pub fn drain_since(c: &rusqlite::Connection) -> Result<Option<i64>> {
    Ok(crate::ledger::get_meta(c, META_DISPATCH_DRAIN)?
        .and_then(|v| v.parse().ok()))
}

/// Turn the dispatch pause on (`since` = start ts) or off. Events belong to
/// the flow around it, not to this toggle.
pub fn drain_set(c: &rusqlite::Connection, on: bool, since: i64) -> Result<()> {
    if on {
        crate::ledger::set_meta(c, META_DISPATCH_DRAIN, &since.to_string())?;
    } else {
        c.execute(
            "DELETE FROM meta WHERE key = ?1",
            rusqlite::params![META_DISPATCH_DRAIN],
        )?;
    }
    Ok(())
}

/// Full-table read with no limit — the snapshot dump's input.
pub fn all_rows(c: &rusqlite::Connection) -> Result<Vec<QueueRow>> {
    let sql = format!("SELECT {COLS} FROM task_queue ORDER BY created_at ASC");
    let mut st = c.prepare(&sql)?;
    let rows = st
        .query_map([], row_of)?
        .collect::<std::result::Result<Vec<QueueRow>, _>>()?;
    Ok(rows)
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

/// Active-only listing (the default `queue list` view): queued, claimed,
/// delivered and review rows, newest first. Terminal rows live in the
/// stats/archive faces.
pub fn list_active(c: &rusqlite::Connection, limit: u32) -> Result<Vec<QueueRow>> {
    let sql = format!(
        "SELECT {COLS} FROM task_queue
         WHERE status IN ('queued','claimed','delivered','review')
         ORDER BY created_at DESC LIMIT ?1"
    );
    let mut st = c.prepare(&sql)?;
    let rows = st
        .query_map([limit as i64], row_of)?
        .collect::<std::result::Result<Vec<QueueRow>, _>>()?;
    Ok(rows)
}

/// Listing face with the source filter (SRCQUEUE-001 `queue list --source`).
pub fn list_src(
    c: &rusqlite::Connection,
    status: Option<&str>,
    source: Option<&str>,
    limit: u32,
) -> Result<Vec<QueueRow>> {
    let mut sql = format!("SELECT {COLS} FROM task_queue WHERE 1=1");
    if status.is_some() {
        sql.push_str(" AND status=?1");
    }
    if source.is_some() {
        sql.push_str(&format!(
            " AND source=?{}",
            if status.is_some() { 2 } else { 1 }
        ));
    }
    sql.push_str(&format!(" ORDER BY created_at DESC LIMIT {}", limit));
    let mut st = c.prepare(&sql)?;
    let rows = match (status, source) {
        (Some(s), Some(src)) => st
            .query_map(rusqlite::params![s, src], row_of)?
            .collect::<std::result::Result<Vec<QueueRow>, _>>()?,
        (Some(s), None) => st
            .query_map(rusqlite::params![s], row_of)?
            .collect::<std::result::Result<Vec<QueueRow>, _>>()?,
        (None, Some(src)) => st
            .query_map(rusqlite::params![src], row_of)?
            .collect::<std::result::Result<Vec<QueueRow>, _>>()?,
        (None, None) => st
            .query_map([], row_of)?
            .collect::<std::result::Result<Vec<QueueRow>, _>>()?,
    };
    Ok(rows)
}

/// One grouped completion row (SRCQUEUE-001 archive increment ③): the
/// `queue stats` view summarizing done/failed by repo × source × day,
/// main table and archive table summed together.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct QueueStat {
    pub repo: String,
    pub source: String,
    pub day: String,
    pub done: i64,
    pub failed: i64,
}

/// Completion summary across BOTH tables (main + archive). The totals must
/// be invariant under archival — stats reads the union, never just the
/// main table.
pub fn stats(c: &rusqlite::Connection) -> Result<Vec<QueueStat>> {
    let mut st = c.prepare(
        "SELECT repo, source, day, SUM(done), SUM(failed) FROM (
             SELECT repo, source,
                    strftime('%Y-%m-%d', completed_at, 'unixepoch', 'localtime') AS day,
                    status='done' AS done, status='failed' AS failed
             FROM task_queue
             WHERE status IN ('done','failed') AND completed_at IS NOT NULL
             UNION ALL
             SELECT repo, source,
                    strftime('%Y-%m-%d', completed_at, 'unixepoch', 'localtime') AS day,
                    status='done' AS done, status='failed' AS failed
             FROM task_archive
             WHERE status IN ('done','failed') AND completed_at IS NOT NULL
         ) GROUP BY repo, source, day ORDER BY day DESC, repo, source",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(QueueStat {
                repo: r.get(0)?,
                source: r.get(1)?,
                day: r.get(2)?,
                done: r.get(3)?,
                failed: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<QueueStat>, _>>()?;
    Ok(rows)
}

/// Archive one batch (SRCQUEUE-001 archive increment ②): terminal rows whose
/// completed_at is older than `cutoff` move into task_archive inside a
/// single transaction — INSERT SELECT + DELETE together, so an interrupted
/// run either moves the row or leaves it, never loses it. Returns the
/// number of rows archived.
pub fn archive_due(c: &rusqlite::Connection, cutoff: i64) -> Result<usize> {
    let ids: Vec<String> = {
        let mut st = c.prepare(
            "SELECT id FROM task_queue
             WHERE status IN ('done','failed')
               AND completed_at IS NOT NULL AND completed_at < ?1",
        )?;
        let out = st
            .query_map([cutoff], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        out
    };
    if ids.is_empty() {
        return Ok(0);
    }
    let now = now_secs();
    c.execute_batch(&format!(
        "BEGIN IMMEDIATE;
         INSERT INTO task_archive ({COLS}, archived_at)
         SELECT {COLS}, {now}
         FROM task_queue
         WHERE status IN ('done','failed')
           AND completed_at IS NOT NULL AND completed_at < {cutoff};
         DELETE FROM task_queue
         WHERE status IN ('done','failed')
           AND completed_at IS NOT NULL AND completed_at < {cutoff};
         COMMIT;"
    ))?;
    Ok(ids.len())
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
    fn submit_parses_requires_header_into_the_row() {
        let c = mem_db();
        let path =
            mk_task("# caps task\n[requires: android-real, ios-sign]\nacceptance: caps routing\n");
        let id = submit(&c, path.to_str().unwrap(), "fleetd", 1, true).unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(
            row.requires, "[\"android-real\",\"ios-sign\"]",
            "requires parsed at submit, not at dispatch"
        );
        // legacy rows keep an empty JSON array (no capability gate)
        let legacy = mk_task("# plain task\n");
        let id = submit(&c, legacy.to_str().unwrap(), "fleetd", 1, true).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().requires, "[]");
    }

    #[test]
    fn release_waiting_keeps_the_job_queued_without_attempt_penalty() {
        let c = mem_db();
        let path = mk_task("# caps task\n[requires: android-real]\n");
        let id = submit(&c, path.to_str().unwrap(), "fleetd", 1, true).unwrap();
        let claimed = claim_next(&c, "serve").unwrap().unwrap();
        assert_eq!(claimed.id, id);
        release_waiting(&c, &id, "waiting-caps: android-real").unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.attempt, 0, "waiting is not a failed attempt");
        assert_eq!(row.note.as_deref(), Some("waiting-caps: android-real"));
        assert!(
            claim_next(&c, "serve").unwrap().is_some(),
            "eligible again next tick"
        );
    }

    #[test]
    fn park_note_does_not_survive_delivery() {
        // A park note explains why a row is NOT progressing. Once the
        // dispatcher hands the row to a seat it IS progressing, so the note
        // is resolved and must go — otherwise a delivered-and-reviewing
        // row still reads "waiting: local stream seat unavailable" and is
        // indistinguishable from a live park (24 such rows observed
        // 2026-12-08, across attempts that had already been claimed).
        let c = mem_db();
        let path = mk_task("# stream task\n");
        let id = submit(&c, path.to_str().unwrap(), "fleetd", 1, true).unwrap();
        claim_next(&c, "serve").unwrap().unwrap();
        release_waiting(&c, &id, "waiting: local stream seat unavailable").unwrap();
        let parked = get_row(&c, &id).unwrap();
        assert_eq!(
            parked.note.as_deref(),
            Some("waiting: local stream seat unavailable")
        );

        claim_next(&c, "serve").unwrap().unwrap();
        mark_delivered(&c, &id, "fleetd").unwrap();
        let delivered = get_row(&c, &id).unwrap();
        assert_eq!(delivered.status, "delivered");
        assert_eq!(
            delivered.note, None,
            "delivery clears the resolved park reason"
        );
    }

    #[test]
    fn concurrent_claim_takes_each_job_exactly_once() {
        // Acceptance: two seats racing for the same queue — only one
        // claim succeeds per job.
        let c = mem_db();
        let path = mk_task("# task\nacceptance: self-check\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-a", 5, true).unwrap();
        let a = claim_next(&c, "seat-a").unwrap();
        let b = claim_next(&c, "seat-b").unwrap();
        assert_eq!(a.as_ref().map(|r| &r.id), Some(&id));
        assert!(b.is_none(), "second claim must see an empty queue");
        // And the claim is owned by seat-a only.
        let again = claim_next(&c, "seat-b").unwrap();
        assert!(again.is_none());
    }

    #[test]
    fn claim_prefers_the_seat_repo_and_never_takes_foreign_jobs() {
        // CLAIM-REPO-001, tightened by QUEUE-CLAIM-ORDER-001: `queue claim
        // falcon` with kode rows queued ahead must NOT hand falcon kode's
        // job — and once falcon's own repo is drained, an idle falcon stays
        // idle instead of falling back to the global queue. A foreign job
        // is unworkable in falcon's workspace; foreign work belongs to the
        // dispatcher's routing face.
        let c = mem_db();
        let path = mk_task("# task\nacceptance: self-check\n");
        // kode's job is older AND higher priority (lower number): under the
        // old global pop it would always beat falcon's own row.
        let kode_job = submit(&c, path.to_str().unwrap(), "kode", 1, true).unwrap();
        let falcon_job = submit(&c, path.to_str().unwrap(), "falcon", 5, true).unwrap();
        let claimed = claim_next(&c, "falcon").unwrap().unwrap();
        assert_eq!(
            claimed.repo, "falcon",
            "a seat claims its own repo's job first, never another repo's head"
        );
        assert_eq!(claimed.id, falcon_job);
        // Own repo drained -> falcon stays idle. kode's job is NOT handed
        // to falcon — it keeps waiting for its own seat or the dispatcher.
        assert!(claim_next(&c, "falcon").unwrap().is_none());
        assert_eq!(get_row(&c, &kode_job).unwrap().status, "queued");
        // The dispatcher keeps the global pop (routes to any host).
        let d = claim_next(&c, DISPATCHER).unwrap().unwrap();
        assert_eq!(d.id, kode_job, "serve must keep claiming across all repos");
    }

    #[test]
    fn claim_window_ranks_the_full_backlog_by_effective_priority() {
        // QUEUE-CLAIM-ORDER-001: an unordered LIMIT 64 window dropped the
        // best candidates once the backlog passed 64 — a 24h-waited job
        // starved behind a flood of fresh submissions and never claimed.
        // The window itself must be ranked by the aging rule.
        let c = mem_db();
        let mut fresh = Vec::new();
        for _ in 0..70 {
            let p = mk_task("# fresh\nacceptance: self-check\n");
            fresh.push(submit(&c, p.to_str().unwrap(), "r", 3, true).unwrap());
        }
        let old_path = mk_task("# old\nacceptance: self-check\n");
        let old_id = submit(&c, old_path.to_str().unwrap(), "r", 4, true).unwrap();
        c.execute(
            "UPDATE task_queue SET created_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 24 * 3600, old_id],
        )
        .unwrap();
        // The two orderings must agree: the aged pri=4 ranks below the
        // fresh pri=3 flood under core's rule — the SQL window says the
        // same thing or this test is lying.
        let now = now_secs();
        let aged_eff = q::effective_priority(4, now - 24 * 3600, now);
        let fresh_eff = q::effective_priority(3, now, now);
        assert!(aged_eff < fresh_eff, "{aged_eff} !< {fresh_eff}");
        let first = claim_next(&c, DISPATCHER).unwrap().unwrap();
        assert_eq!(first.id, old_id, "the aged job outranks the fresh flood");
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
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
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
        claim_next(&c, "seat-x").unwrap();
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 10_000, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        assert!(dead.is_empty());
        // Third cycle: attempt 2 -> 3 crosses the cap -> dead letter.
        claim_next(&c, "seat-x").unwrap();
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

    /// QUEUE-DOC-DRIFT-001: the two reclaim layers compose — the eta sweep
    /// requeues a doubly-stale claim first, the backstop skips the row it
    /// already requeued, so one tick means exactly one reclaim (attempt
    /// bumped once, mirror settled, second call a no-op).
    #[test]
    fn reclaim_layers_compose_without_double_processing() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        // The seat pulled a mirror row, declared a 60 s eta, then went
        // silent past both horizons (2x eta = 2 min, backstop = 45 min).
        crate::seatqueue::pull_pending(&c, "seat-x", &id).unwrap();
        crate::seatqueue::report_progress(&c, "seat-x", &id, 10, Some(60)).unwrap();
        let old = now_secs() - 600;
        c.execute(
            "UPDATE seat_queue SET heartbeat_at=?1 WHERE task_id=?2",
            rusqlite::params![old, id],
        )
        .unwrap();
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![old, id],
        )
        .unwrap();

        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()], "eta sweep requeues first");
        assert!(dead.is_empty());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.attempt, 1, "exactly one reclaim this tick");
        let mirror: String = c
            .query_row(
                "SELECT state FROM seat_queue WHERE task_id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mirror, "expired", "the sweep settles its own mirror");

        // The next tick has nothing left to do — no further attempt bump.
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert!(requeued.is_empty() && dead.is_empty());
        assert_eq!(get_row(&c, &id).unwrap().attempt, 1);
    }

    #[test]
    fn stale_review_requeues_with_attempt_plus_one() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 3, true).unwrap();
        claim_next(&c, "serve").unwrap();
        request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        // A verdict one hour old is pending, not lost: untouched.
        c.execute(
            "UPDATE task_queue SET review_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 3600, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert!(requeued.is_empty() && dead.is_empty());
        // 25h old: the review is lost. Requeue with attempt+1 and clear
        // the in-flight stamps so the job claims and dedups again.
        c.execute(
            "UPDATE task_queue SET review_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 25 * 3600, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        assert!(dead.is_empty());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.attempt, 1);
        assert_eq!(row.note.as_deref(), Some("review-stale reclaim"));
        let review_at: Option<i64> = c
            .query_row("SELECT review_at FROM task_queue WHERE id=?1", [&id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(review_at.is_none(), "requeue clears the review stamp");
        assert_eq!(
            c.query_row(
                "SELECT COUNT(*) FROM task_queue WHERE status='review'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    #[test]
    fn legacy_review_without_stamp_falls_back_to_claim_age() {
        let c = mem_db();
        let path = mk_task("# t\n");
        // A pre-v16 row: review_at NULL, claimed_at long past.
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, priority, preemptible,
                 status, claimed_by, claimed_at, attempt, created_at, note)
             VALUES ('legacy-rv', 'r', ?1, 3, 1, 'review', 'serve', ?2, 0, ?2, 'old')",
            rusqlite::params![path.to_str().unwrap(), now_secs() - 30 * 3600],
        )
        .unwrap();
        let (requeued, _) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec!["legacy-rv".to_string()]);
        let row = get_row(&c, "legacy-rv").unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.attempt, 1);
        assert_eq!(row.note.as_deref(), Some("review-stale reclaim"));
    }

    #[test]
    fn stale_review_dead_letters_at_attempt_cap() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 3, true).unwrap();
        claim_next(&c, "serve").unwrap();
        request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
        // One more stale reclaim would increment past MAX_ATTEMPTS.
        c.execute(
            "UPDATE task_queue SET attempt=2, review_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 25 * 3600, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert!(requeued.is_empty());
        assert_eq!(dead, vec![id.clone()]);
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "failed");
        assert!(row
            .note
            .unwrap()
            .contains("dead letter: review-stale reclaim"));
    }

    #[test]
    fn dead_seat_requeues_only_locally_hosted_sessions() {
        let c = mem_db();
        let path = mk_task("# t\n");
        // Two in-flight jobs: one on a seat this flagship hosted before,
        // one on a remote-only seat we have never seen in tmux.
        let local = submit(&c, path.to_str().unwrap(), "seat-l", 3, true).unwrap();
        claim_next(&c, "seat-l").unwrap();
        let remote = submit(&c, path.to_str().unwrap(), "seat-remote", 3, true).unwrap();
        claim_next(&c, "seat-remote").unwrap();
        let (requeued, dead) =
            reclaim_dead_seats(&c, &["seat-remote".into()], &["seat-l".into()]).unwrap();
        // seat-l: known-local but session gone -> its job requeues.
        assert_eq!(requeued, vec![local.clone()]);
        let row = get_row(&c, &local).unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.attempt, 1);
        assert_eq!(
            row.note.as_deref(),
            Some("reclaimed: seat tmux session gone")
        );
        assert_eq!(row.claimed_by, None);
        // seat-remote: alive and never local here -> untouched even though
        // it holds an in-flight job.
        let row = get_row(&c, &remote).unwrap();
        assert_eq!(row.status, "claimed");
        assert_eq!(row.attempt, 0);
        // A seat present in the live snapshot is alive regardless.
        let (requeued, _) =
            reclaim_dead_seats(&c, &["seat-remote".into()], &["seat-remote".into()]).unwrap();
        assert!(requeued.is_empty());
    }

    #[test]
    fn dead_seat_sweeps_delivered_rows_and_dead_letters_at_cap() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-l", 3, true).unwrap();
        claim_next(&c, "seat-l").unwrap();
        mark_delivered(&c, &id, "seat-l").unwrap();
        // delivered rows hold work too: swept like claimed ones.
        let (requeued, _) = reclaim_dead_seats(&c, &[], &["seat-l".into()]).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        // Put it back in flight at the last attempt: the dead seat takes
        // the job to the grave (dead letter), not another queue lap.
        claim_next(&c, "seat-l").unwrap();
        c.execute(
            "UPDATE task_queue SET attempt=2 WHERE id=?1",
            rusqlite::params![id],
        )
        .unwrap();
        let (_, dead) = reclaim_dead_seats(&c, &[], &["seat-l".into()]).unwrap();
        assert_eq!(dead, vec![id.clone()]);
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "failed");
        assert!(row
            .note
            .unwrap()
            .contains("dead letter: seat tmux session gone"));
    }

    #[test]
    fn done_requires_evidence_and_owner() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        // Wrong seat.
        assert!(request_done(&c, &id, "seat-other", path.to_str().unwrap()).is_err());
        // No evidence.
        assert!(request_done(&c, &id, "seat-x", "  ").is_err());
        // Evidence on an adversarial task -> review, not done.
        let out = request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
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
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        let out = request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        assert_eq!(out, DoneOutcome::DirectDone);
        assert_eq!(get_row(&c, &id).unwrap().status, "done");
    }

    #[test]
    fn review_fail_rejects_a_done_attempt() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: user-verify\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        review(&c, &id, false, Some("broken")).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "failed");
    }

    #[test]
    fn stale_review_pass_after_reclaim_is_a_conflict() {
        // GATE-STATE-RACE-001: the review-stale sweep requeues a parked
        // verdict; the orchestrator's pass that raced the sweep must be
        // refused — the reclaim result (queued, attempt bumped) stands
        // instead of being overwritten to done.
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        c.execute(
            "UPDATE task_queue SET review_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - q::REVIEW_STALE_SECS - 5, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        assert!(dead.is_empty());
        assert_eq!(get_row(&c, &id).unwrap().status, "queued");
        // The stale pass lands after the reclaim: refused, nothing written.
        let err = review(&c, &id, true, Some("late pass")).unwrap_err();
        assert!(err.to_string().contains("not awaiting review"), "{err}");
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued", "the reclaim result stands");
        assert_eq!(row.completed_at, None, "the stale pass wrote nothing");
    }

    #[test]
    fn review_verdicts_are_single_winner() {
        // GATE-STATE-RACE-001: pass and reject racing the same parked row —
        // only the first verdict applies; the second is refused and the
        // row keeps the winner's state.
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        review(&c, &id, true, Some("pass")).unwrap();
        let err = review(&c, &id, false, Some("late reject")).unwrap_err();
        assert!(err.to_string().contains("not awaiting review"), "{err}");
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "done");
        assert_eq!(row.note.as_deref(), Some("pass"));
    }

    #[test]
    fn seat_fail_cannot_kill_a_parked_review() {
        // GATE-STATE-RACE-001: fail() checks ownership only, and the row
        // keeps claimed_by through the review hand-off — without a state
        // guard the seat's stale failure silently overwrites the parked
        // verdict and its evidence.
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        let err = fail(&c, &id, "seat-x", "changed my mind").unwrap_err();
        assert!(err.to_string().contains("state conflict"), "{err}");
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "review", "the parked verdict stands");
        assert_eq!(row.evidence_path.as_deref(), Some(path.to_str().unwrap()));
        assert_eq!(row.completed_at, None);
    }

    #[test]
    fn stale_done_after_reclaim_is_a_conflict() {
        // GATE-STATE-RACE-001: the seat's done races a heartbeat reclaim —
        // the row is already requeued (attempt bumped); the stale done is
        // refused and the reclaim result preserved.
        let c = mem_db();
        let path = mk_task("# t\nacceptance: self-check\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        c.execute(
            "UPDATE task_queue SET heartbeat_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - q::RECLAIM_TIMEOUT_SECS - 5, id],
        )
        .unwrap();
        let (requeued, dead) = reclaim_stale(&c).unwrap();
        assert_eq!(requeued, vec![id.clone()]);
        assert!(request_done(&c, &id, "seat-x", path.to_str().unwrap()).is_err());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued", "the reclaim result stands");
        assert_eq!(row.evidence_path, None);
        assert_eq!(row.completed_at, None);
    }

    #[test]
    fn claim_exclusion_reaches_candidates_behind_a_blocked_head() {
        // QUEUE-CAPS-HEAD-001: the drain released a caps-blocked head back
        // to queued this tick — the exclusion list must keep the walk from
        // handing the same row straight back (the 11-30 livelock) so a
        // compliant later candidate claims on the same pass.
        let c = mem_db();
        let blocked = mk_task("# blocked\n[requires: missing-cap]\n");
        let good = mk_task("# good\n");
        let blocked_id = submit(&c, blocked.to_str().unwrap(), "r", 5, true).unwrap();
        let good_id = submit(&c, good.to_str().unwrap(), "r", 9, true).unwrap();
        // Nothing excluded: the higher-priority blocked head wins.
        let head = claim_next(&c, DISPATCHER).unwrap().unwrap();
        assert_eq!(head.id, blocked_id);
        // Simulate the drain's caps-miss: release (attempt untouched), then
        // re-claim with the head excluded.
        release_waiting(&c, &blocked_id, "waiting-caps: missing-cap").unwrap();
        let next = claim_next_excluding(&c, DISPATCHER, &[blocked_id.clone()])
            .unwrap()
            .unwrap();
        assert_eq!(next.id, good_id, "the compliant candidate claims same tick");
        let held = get_row(&c, &blocked_id).unwrap();
        assert_eq!(held.status, "queued", "the head keeps waiting, untouched");
        assert_eq!(held.attempt, 0, "a caps release never attempt-counts");
        // Excluding everything hands back None — no spin material left.
        release_waiting(&c, &next.id, "waiting-caps").unwrap();
        assert!(
            claim_next_excluding(&c, DISPATCHER, &[blocked_id.clone(), next.id.clone()])
                .unwrap()
                .is_none()
        );
        // Next tick (exclusion dropped): the blocked head is offered again —
        // capability recovery re-dispatches it.
        let again = claim_next(&c, DISPATCHER).unwrap().unwrap();
        assert_eq!(again.id, blocked_id);
        // And the repo-scoped seat face never applies the dispatcher's
        // exclusions (different caller, own window).
        let seat_take = claim_next(&c, "r").unwrap().unwrap();
        assert_eq!(seat_take.id, good_id, "seat face ignores tick exclusions");
    }

    #[test]
    fn evidence_reference_shapes() {
        // GATE-EVIDENCE-001: the accepted reference shapes — a resolvable
        // local path, an explicit URL, an scp-style cross-machine
        // reference; a bare path to nothing is refused.
        let real = mk_task("# evidence\n");
        let p = real.to_str().unwrap();
        assert!(validate_evidence_reference(p).is_ok());
        assert!(validate_evidence_reference("https://host/evidence/x.md").is_ok());
        assert!(validate_evidence_reference("work-runner:/var/log/ev.md").is_ok());
        assert!(validate_evidence_reference("imac:C:\\ev\\x.md").is_ok());
        // A directory counts (non-empty is the watchdog's probe, not ours).
        assert!(validate_evidence_reference("/tmp").is_ok());
        // Windows drive letter stays a local path — refused when missing.
        assert!(validate_evidence_reference("C:\\nope\\x.md").is_err());
        assert!(validate_evidence_reference("/nope/never-was.md").is_err());
        assert!(validate_evidence_reference("   ").is_err());
    }

    #[test]
    fn evidence_that_resolves_to_nothing_cannot_close_a_job() {
        // GATE-EVIDENCE-001: the whole cited hole — `queue done` with a
        // nonexistent path must be refused at hand-off, not waved through
        // to a review pass that lands done on thin air.
        let c = mem_db();
        let path = mk_task("# t\nacceptance: self-check\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        let err = request_done(&c, &id, "seat-x", "/nope/never-was.md").unwrap_err();
        assert!(err.to_string().contains("evidence missing"), "{err}");
        assert_eq!(get_row(&c, &id).unwrap().status, "claimed");
        // The same reference to a real file closes.
        let out = request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        assert_eq!(out, DoneOutcome::DirectDone);
    }

    #[test]
    fn evidence_deleted_after_done_cannot_pass_review() {
        // GATE-EVIDENCE-001: the verdict re-verifies — evidence that
        // existed at hand-off but vanished since keeps the row parked.
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap().unwrap();
        let out = request_done(&c, &id, "seat-x", path.to_str().unwrap()).unwrap();
        assert_eq!(out, DoneOutcome::Review);
        std::fs::remove_file(&path).unwrap();
        let err = review(&c, &id, true, Some("late pass")).unwrap_err();
        assert!(err.to_string().contains("evidence missing"), "{err}");
        assert_eq!(get_row(&c, &id).unwrap().status, "review", "row stays parked");
    }

    #[test]
    fn fail_only_by_owner_or_dispatcher() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
        claim_next(&c, "seat-x").unwrap();
        assert!(fail(&c, &id, "seat-other", "x").is_err());
        assert!(fail(&c, &id, "seat-x", "gave up").is_ok());
        assert_eq!(get_row(&c, &id).unwrap().status, "failed");
    }

    #[test]
    fn heartbeat_keeps_claim_alive() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "seat-x", 5, true).unwrap();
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

    /// QUEUE-002 tier 2: the evicted job returns to queued for a later
    /// resume (attempt+1, claim cleared, reason on the row); a double
    /// preempt is a no-op.
    #[test]
    fn preempt_release_requeues_for_resume_and_is_a_noop_when_settled() {
        let c = mem_db();
        let path = mk_task("# victim\nacceptance: resume later\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 6, true).unwrap();
        let claimed = claim_next(&c, "serve").unwrap().unwrap();
        assert_eq!(claimed.id, id);

        let reason = "preempted (session): seat seat-v interrupted for w (pri 5)";
        assert!(preempt_release(&c, &id, reason).unwrap());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "queued", "evicted, not failed — resume is the point");
        assert_eq!(row.attempt, 1);
        assert_eq!(row.claimed_by, None);
        assert_eq!(row.note.as_deref(), Some(reason));

        // Not running anymore: a double preempt changes nothing.
        assert!(!preempt_release(&c, &id, "again").unwrap());
        assert_eq!(get_row(&c, &id).unwrap().attempt, 1);
        // And an unknown id is the same harmless no-op.
        assert!(!preempt_release(&c, "nope", "x").unwrap());
    }

    /// QUEUE-002 tier 2 at the cap: repeated preemption dead-letters like
    /// any other reclaim — resume is not an infinite retry loop.
    #[test]
    fn preempt_release_dead_letters_at_the_attempt_cap() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: bounded\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 6, true).unwrap();
        c.execute("UPDATE task_queue SET attempt=2 WHERE id=?1", [&id])
            .unwrap();
        claim_next(&c, "serve").unwrap();
        assert!(preempt_release(&c, &id, "preempted again").unwrap());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "failed");
        assert!(row.note.unwrap().contains("dead letter"));
    }

    /// QUEUE-002 tier 3: the killed job fails outright with the attempt
    /// counter moved; settled and unknown ids are no-ops.
    #[test]
    fn preempt_kill_fails_the_victim_once() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: kill is terminal\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 9, true).unwrap();
        claim_next(&c, "serve").unwrap();

        let reason = "preempted (kill): seat seat-k interrupted for w (pri 5)";
        assert!(preempt_kill(&c, &id, reason).unwrap());
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "failed");
        assert_eq!(row.attempt, 1, "a kill is never free");
        assert_eq!(row.claimed_by, None);
        assert_eq!(row.note.as_deref(), Some(reason));

        assert!(!preempt_kill(&c, &id, "again").unwrap());
        assert!(!preempt_kill(&c, "nope", "x").unwrap());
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
        request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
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

    #[test]
    fn submit_inlines_the_body_and_dedup_collapses_in_flight() {
        let c = mem_db();
        let path = mk_task("# brief body\nkeep me\n");
        let id = submit_with(
            &c,
            SubmitOpts {
                task_file: path.to_str().unwrap(),
                repo: "r",
                priority: 3,
                preemptible: true,
                source: "todo",
                kind: Some("todo-item"),
                dedup_key: Some("r|todo|abc"),
                body: None,
                note: None,
            },
        )
        .unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.source, "todo");
        assert_eq!(row.kind.as_deref(), Some("todo-item"));
        // Persistence increment ①: the body lives in the row now.
        assert_eq!(row.task_brief.as_deref(), Some("# brief body\nkeep me\n"));
        assert_eq!(task_body(&row), "# brief body\nkeep me\n");
        // Same dedup_key while in flight: same id back, no second row.
        let again = submit_with(
            &c,
            SubmitOpts {
                task_file: path.to_str().unwrap(),
                repo: "r",
                priority: 3,
                preemptible: true,
                source: "todo",
                kind: Some("todo-item"),
                dedup_key: Some("r|todo|abc"),
                body: None,
                note: None,
            },
        )
        .unwrap();
        assert_eq!(again, id);
        assert_eq!(list(&c, None, 10).unwrap().len(), 1);
        // Terminal state frees the key: a re-submit enqueues a new row.
        claim_next(&c, "serve").unwrap();
        request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
        // No acceptance header = adversarial gate: the verdict parks in
        // review, and review (like every in-flight state) blocks dedup.
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        // Pass the verdict: now terminal, the key frees.
        review(&c, &id, true, Some("ok")).unwrap();
        let fresh = submit_with(
            &c,
            SubmitOpts {
                task_file: path.to_str().unwrap(),
                repo: "r",
                priority: 3,
                preemptible: true,
                source: "todo",
                kind: Some("todo-item"),
                dedup_key: Some("r|todo|abc"),
                body: None,
                note: None,
            },
        )
        .unwrap();
        assert_ne!(fresh, id);
        assert_eq!(list(&c, None, 10).unwrap().len(), 2);
    }

    #[test]
    fn review_blocks_dedup_until_a_verdict_lands() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let opts = |dedup: &'static str| SubmitOpts {
            task_file: path.to_str().unwrap(),
            repo: "r",
            priority: 3,
            preemptible: true,
            source: "todo",
            kind: Some("todo-item"),
            dedup_key: Some(dedup),
            body: None,
            note: None,
        };
        let id = submit_with(&c, opts("r|todo|rv")).unwrap();
        claim_next(&c, "serve").unwrap();
        request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        // review is in-flight: the pending verdict must not be duplicated.
        let again = submit_with(&c, opts("r|todo|rv")).unwrap();
        assert_eq!(again, id);
        assert_eq!(list(&c, None, 10).unwrap().len(), 1);
        // Verdict lands (done): the key frees for the next occurrence.
        review(&c, &id, true, Some("ok")).unwrap();
        let fresh = submit_with(&c, opts("r|todo|rv")).unwrap();
        assert_ne!(fresh, id);
        assert_eq!(list(&c, None, 10).unwrap().len(), 2);
    }

    #[test]
    fn concurrent_submit_with_same_dedup_key_lands_one_row() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::{mpsc, Arc, Barrier};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-qtest-dedup-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("conc.db");
        let path = mk_task("# t\n");
        let tf = path.to_str().unwrap().to_string();
        // Schema owner first, then one connection per thread.
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA busy_timeout=5000;").unwrap();
            crate::ledger::migrate(&c).unwrap();
        }
        let barrier = Arc::new(Barrier::new(2));
        let (tx, rx) = mpsc::channel();
        for t in 0..2 {
            let db = db.clone();
            let tf = tf.clone();
            let barrier = barrier.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let c = rusqlite::Connection::open(&db).unwrap();
                c.execute_batch("PRAGMA busy_timeout=5000;").unwrap();
                barrier.wait();
                let id = submit_with(
                    &c,
                    SubmitOpts {
                        task_file: &tf,
                        repo: "r",
                        priority: 3,
                        preemptible: true,
                        source: "todo",
                        kind: Some("todo-item"),
                        dedup_key: Some("r|todo|conc"),
                        body: None,
                        note: None,
                    },
                )
                .unwrap();
                tx.send(id).unwrap();
                let _ = t;
            });
        }
        drop(tx);
        let a = rx.recv().unwrap();
        let b = rx.recv().unwrap();
        assert_eq!(a, b, "both threads must land on the same row");
        let c = rusqlite::Connection::open(&db).unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "dedup must collapse concurrent submits to one row");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aging_moves_a_two_hour_waited_pri4_ahead_of_fresh_pri3() {
        let c = mem_db();
        let old = mk_task("# old\n");
        let fresh = mk_task("# fresh\n");
        let old_id = submit(&c, old.to_str().unwrap(), "r", 4, true).unwrap();
        submit(&c, fresh.to_str().unwrap(), "r", 3, true).unwrap();
        // The pri=4 job has waited 2h+ (spec acceptance case).
        c.execute(
            "UPDATE task_queue SET created_at=?1 WHERE id=?2",
            rusqlite::params![now_secs() - 7200 - 1, old_id],
        )
        .unwrap();
        // Spec acceptance: the waiter must be claimed FIRST.
        let head = claim_next(&c, "serve").unwrap().unwrap();
        assert_eq!(head.id, old_id);
    }

    #[test]
    fn skipped_is_terminal_and_excluded_from_active_counts() {
        let c = mem_db();
        let path = mk_task("# t\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 3, true).unwrap();
        claim_next(&c, "serve").unwrap();
        mark_skipped(&c, &id, "todo line already checked off").unwrap();
        let row = get_row(&c, &id).unwrap();
        assert_eq!(row.status, "skipped");
        assert!(row.completed_at.is_some());
        assert_eq!(active_count(&c).unwrap(), 0);
    }

    #[test]
    fn review_is_parked_and_excluded_from_active_count() {
        let c = mem_db();
        let path = mk_task("# t\nacceptance: adversarial\n");
        let id = submit(&c, path.to_str().unwrap(), "r", 3, true).unwrap();
        claim_next(&c, "serve").unwrap();
        mark_delivered(&c, &id, "serve").unwrap();
        assert_eq!(active_count(&c).unwrap(), 1);
        // Entering review parks the verdict: the capacity slot must free up
        // or parked review rows starve the queue (33 stale review rows filled
        // every slot and left queued jobs unclaimed, 2026-12-02).
        request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
        assert_eq!(get_row(&c, &id).unwrap().status, "review");
        assert_eq!(active_count(&c).unwrap(), 0);
    }

    #[test]
    fn legacy_row_without_brief_falls_back_to_the_file() {
        let c = mem_db();
        let path = mk_task("# legacy body\n");
        // A pre-v7 row: only the original columns, task_brief NULL.
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, priority, preemptible,
                 status, attempt, created_at)
             VALUES ('legacy', 'r', ?1, 5, 1, 'queued', 0, ?2)",
            rusqlite::params![path.to_str().unwrap(), now_secs()],
        )
        .unwrap();
        let row = get_row(&c, "legacy").unwrap();
        assert_eq!(row.source, "user");
        assert!(row.task_brief.is_none());
        assert_eq!(task_body(&row), "# legacy body\n");
        // It claims, delivers and completes like any other row.
        let claimed = claim_next(&c, "serve").unwrap().unwrap();
        assert_eq!(claimed.id, "legacy");
    }

    #[test]
    fn archive_moves_terminal_rows_and_stats_sums_both_tables() {
        let c = mem_db();
        let done_id = {
            let path = mk_task("# t\nacceptance: self-check\n");
            let id = submit(&c, path.to_str().unwrap(), "repo-a", 1, true).unwrap();
            claim_next(&c, "serve").unwrap();
            request_done(&c, &id, "serve", path.to_str().unwrap()).unwrap();
            id
        };
        {
            let path = mk_task("# t\n");
            let id = submit(&c, path.to_str().unwrap(), "repo-b", 2, true).unwrap();
            claim_next(&c, "serve").unwrap();
            fail(&c, &id, "serve", "broke").unwrap();
        }
        // One fresh terminal row that must NOT archive (inside 24h).
        let cutoff = now_secs() - 24 * 3600 - 60;
        c.execute(
            "UPDATE task_queue SET completed_at=?1
             WHERE id IN (?2, (SELECT id FROM task_queue WHERE status='failed'))",
            rusqlite::params![cutoff, done_id],
        )
        .unwrap();
        let moved = archive_due(&c, now_secs()).unwrap();
        assert_eq!(moved, 2);
        // Main table shrank to the in-flight rows only; archive holds both.
        let in_main: i64 = c
            .query_row("SELECT COUNT(*) FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(in_main, 0);
        let in_archive: i64 = c
            .query_row("SELECT COUNT(*) FROM task_archive", [], |r| r.get(0))
            .unwrap();
        assert_eq!(in_archive, 2);
        let failed_status: String = c
            .query_row(
                "SELECT status FROM task_archive WHERE repo='repo-b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(failed_status, "failed");
        // stats = main + archive union: 1 done, 1 failed, still visible.
        let st = stats(&c).unwrap();
        assert_eq!(st.iter().map(|s| s.done).sum::<i64>(), 1);
        assert_eq!(st.iter().map(|s| s.failed).sum::<i64>(), 1);
        assert!(st.iter().all(|s| !s.day.is_empty()));
        // Second run is a no-op (nothing left past the cutoff).
        assert_eq!(archive_due(&c, now_secs()).unwrap(), 0);
    }
}
