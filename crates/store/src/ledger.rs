//! Ledger: shared state for the control plane (DESIGN.md §3.7).
//!
//! Two tables:
//! - `tasks`: dispatch records (existing P0 face, moved here from main.rs)
//! - `events`: agent lifecycle events reported by Stop hooks
//!
//! Every event is classified against the seat's in-flight dispatch baseline:
//! completed (HEAD advanced, tree clean) / partial (advanced, dirty) /
//! stalled (HEAD unchanged, dirty) / interrupted (stop without progress).

use anyhow::{Context, Result};
use fleetd_core::verdict::{classify, SeatEvent, Verdict};
use rusqlite::{Connection, OptionalExtension};
use std::path::PathBuf;

/// Home directory cross-platform: HOME first (unix/MSYS), USERPROFILE on
/// Windows. Scheduled-task environments often lack HOME — falling back to "."
/// resolved the db against System32 and broke every store face (2026-11-27).
pub fn home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into())
}

pub fn db_path() -> PathBuf {
    std::env::var("FLEETD_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = home_dir();
            PathBuf::from(home).join(".fleetd/ledger.db")
        })
}

pub fn open() -> Result<Connection> {
    open_at(&db_path())
}

/// [`open`] against an explicit path — the testable core (no env races in
/// parallel tests; production callers never see this split).
pub fn open_at(path: &std::path::Path) -> Result<Connection> {
    let path = path.to_path_buf();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create db dir {}", dir.display()))?;
    }
    let c = Connection::open(&path).with_context(|| format!("open ledger {}", path.display()))?;
    // busy_timeout (FLEETD-DBMETA-001): the first open after a schema bump
    // races the running serve (tray + CLI + serve all open the ledger);
    // waiting on the lock beats failing half-way through a migration.
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000;")?;
    // VERSION-NEGOT-001 (schema half, 2026-12-03 user order): a database a
    // schema version ahead of this binary no longer bricks the process —
    // open degraded (query_only): every read face answers, every write
    // (faces and migrations alike) fails at SQLite level with an explicit
    // error instead of writing into a schema this binary cannot know. The
    // downgrade that run_migrations used to refuse was the "silent" half of
    // the same hazard; now the state is visible via `schema_degraded()`.
    if schema_version(&c).unwrap_or(0) > SCHEMA_VERSION {
        let db = schema_version(&c).unwrap_or(0);
        let _ = SCHEMA_DEGRADED.set(Some((db, SCHEMA_VERSION)));
        c.execute_batch("PRAGMA query_only = ON;")?;
        return Ok(c);
    }
    migrate(&c).with_context(|| format!("migrate ledger {}", path.display()))?;
    Ok(c)
}

/// The degraded read-only state `(db_version, binary_version)` this process
/// opened into, when it did (VERSION-NEGOT-001). Once per process: a fleet
/// cannot half-downgrade mid-run, and every face reads the same verdict.
pub fn schema_degraded() -> Option<(i64, i64)> {
    std::sync::OnceLock::get(&SCHEMA_DEGRADED).copied().flatten()
}

static SCHEMA_DEGRADED: std::sync::OnceLock<Option<(i64, i64)>> = std::sync::OnceLock::new();

// --- schema versioning: meta table + upgrade-only migrations (FLEETD-DBMETA-001) ---
//
// The database records its schema version in a `meta` key/value table (not
// PRAGMA user_version — a table carries the migration history alongside the
// version number). Upgrades run forward only: an old binary opening a newer
// database refuses to start instead of silently tripping over missing
// columns. `SCHEMA_VERSION` bumps by one with every schema change and a
// matching Migration entry is appended below — history is never rewritten.

pub const META_SCHEMA_VERSION: &str = "schema_version";
pub const META_SCHEMA_HISTORY: &str = "schema_history";

/// Latest schema version this binary knows how to write and read.
pub const SCHEMA_VERSION: i64 = 22;

/// The ledger is newer than this binary — the refusal `migrate` gives an
/// old build. Typed rather than a formatted string (MCP-SCHEMA-STALE) so a
/// long-running face can tell "restart me on the current binary" from any
/// other open failure: a `fleetd mcp` server started before a schema bump
/// can never outlive it, and silently answering "ledger error" hides that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaNewer {
    pub current: i64,
    pub supported: i64,
}

impl std::fmt::Display for SchemaNewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "database schema version {} is newer than this fleetd supports ({}); \
             downgrade not supported — update fleetd instead of rolling the binary back",
            self.current, self.supported
        )
    }
}

impl std::error::Error for SchemaNewer {}

/// The schema-newer case of an open/migrate failure, when that is what it
/// was. Works through `with_context` wrappers (`anyhow` keeps the chain).
pub fn schema_newer(err: &anyhow::Error) -> Option<SchemaNewer> {
    err.downcast_ref::<SchemaNewer>().copied()
}

/// Baseline tables (schema v1). CREATE IF NOT EXISTS everywhere: v1 runs
/// over both fresh databases and pre-versioning legacy databases, where the
/// tables already exist and every statement is a no-op.
const BASELINE_SCHEMA: &str = "
         CREATE TABLE IF NOT EXISTS tasks (
            id TEXT PRIMARY KEY,
            host TEXT NOT NULL,
            repo TEXT NOT NULL,
            task_file TEXT NOT NULL,
            state TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            finished_at INTEGER
         );
         CREATE TABLE IF NOT EXISTS seats (
            seat TEXT PRIMARY KEY,
            cwd TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'idle',
            current_tag TEXT,
            baseline_head TEXT,
            updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS jobs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            schedule TEXT NOT NULL,
            command TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 1,
            last_run INTEGER,
            created_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS job_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            job_id INTEGER NOT NULL,
            started INTEGER NOT NULL,
            finished INTEGER NOT NULL,
            exit_code INTEGER NOT NULL,
            output_tail TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS idx_job_runs_job ON job_runs(job_id, started DESC);
         CREATE TABLE IF NOT EXISTS events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            ts INTEGER NOT NULL,
            seat TEXT NOT NULL,
            head TEXT,
            open_count INTEGER,
            dirty_count INTEGER,
            kind TEXT NOT NULL DEFAULT 'stop',
            verdict TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_events_seat ON events(seat, ts DESC);
         CREATE TABLE IF NOT EXISTS dispatches (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            seat TEXT NOT NULL,
            tag TEXT NOT NULL,
            fired_at INTEGER NOT NULL,
            baseline_head TEXT,
            finished_at INTEGER,
            outcome TEXT,
            head_at_finish TEXT,
            open_at_finish INTEGER,
            dirty_at_finish INTEGER,
            note TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_dispatch_seat ON dispatches(seat, fired_at DESC);
         CREATE TABLE IF NOT EXISTS presence (
            seat TEXT PRIMARY KEY,
            state TEXT NOT NULL,
            transcript_path TEXT,
            last_event_ts INTEGER,
            last_output_ts INTEGER,
            pending_tool_use INTEGER,
            open_todos INTEGER,
            blocked_todos INTEGER,
            updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS memory (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            key TEXT NOT NULL,
            seat TEXT,
            tag TEXT,
            content TEXT NOT NULL,
            source TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            UNIQUE(key)
         );
         CREATE INDEX IF NOT EXISTS idx_memory_seat ON memory(seat);
         CREATE INDEX IF NOT EXISTS idx_memory_tag ON memory(tag);";

/// One schema migration step. `up` runs inside a single transaction together
/// with the version stamp and the history append, so a failed step leaves
/// the database — and its version number — exactly as before (SQLite DDL is
/// transactional).
#[derive(Clone)]
pub struct Migration {
    pub version: i64,
    pub description: &'static str,
    pub up: fn(&Connection) -> Result<()>,
}

/// Append one column to a table only when it is missing. Legacy databases
/// (pre-meta, this machine's ledger.db included) already carry columns the
/// old try-ALTER era applied: replaying blind ALTERs over them dies on
/// "duplicate column name", so every column migration is presence-guarded.
/// Fresh databases take the ALTER path; the version stamp keeps it to one
/// run either way.
fn add_column_if_missing(c: &Connection, table: &str, col_ddl: &str) -> Result<()> {
    let name = col_ddl
        .split_whitespace()
        .next()
        .context("add_column_if_missing: empty column definition")?;
    let cols: Vec<String> = c
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |r| r.get(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if cols.iter().any(|col| col == name) {
        return Ok(());
    }
    c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col_ddl};"))?;
    Ok(())
}

/// v1: the baseline table set.
fn m1_baseline(c: &Connection) -> Result<()> {
    c.execute_batch(BASELINE_SCHEMA)?;
    Ok(())
}

/// v2: seats gains the seat-control gate (disabled seats are skipped by
/// every auto-start path; 2026-11-26 falcon incident) and the executor
/// dimension (FLEETD-EXECUTOR-001) — every pre-existing seat is tmux, hence
/// the NOT NULL DEFAULT 'tmux'.
fn m2_seat_gate(c: &Connection) -> Result<()> {
    for col in [
        "stopped_by TEXT",
        "stopped_at INTEGER",
        "executor TEXT NOT NULL DEFAULT 'tmux'",
    ] {
        add_column_if_missing(c, "seats", col)?;
    }
    Ok(())
}

/// v3: dispatches gains the adversarial review gate state machine
/// (FLEETD-GATE-001, 2026-11-28): `state` active → review → done,
/// `acceptance` the task's verification tier, `evidence_path` the reviewer's
/// receipt, `review_note` the rejection reason, `reject_count` the bounce
/// tally. Legacy rows: everything already finished is done (the gate only
/// applies to completions reported after this migration).
fn m3_dispatch_gate(c: &Connection) -> Result<()> {
    for col in [
        "state TEXT NOT NULL DEFAULT 'active'",
        "acceptance TEXT",
        "evidence_path TEXT",
        "review_note TEXT",
        "reject_count INTEGER NOT NULL DEFAULT 0",
    ] {
        add_column_if_missing(c, "dispatches", col)?;
    }
    c.execute_batch(
        "UPDATE dispatches SET state='done'
         WHERE finished_at IS NOT NULL AND finished_at != '' AND state='active';",
    )?;
    Ok(())
}

/// v4: events gains `note` — rejection reasons and gate notifications ride
/// the same event chain the Stop hooks write (free-form payload).
fn m4_event_note(c: &Connection) -> Result<()> {
    add_column_if_missing(c, "events", "note TEXT")
}

/// v5: `task_queue`, the global task queue (FLEETD-QUEUE-001, 2026-11-29).
/// The pre-existing `jobs` table is the cron scheduler's — unrelated
/// semantics, different name on purpose. One row per submitted task;
/// exclusivity/reclaim semantics live in store::queue.
fn m5_task_queue(c: &Connection) -> Result<()> {
    c.execute_batch(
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
            note TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_task_queue_ready
             ON task_queue(status, priority, created_at);",
    )?;
    Ok(())
}

/// m6 (FLEETD-TASKWATCH-001): per-task watchdog state. One row per
/// watched queue job; `last_head` is the repo HEAD seen at the previous
/// check, `stall_count` accumulates no-change checks, `last_state` is the
/// last notified condition ('ok'|'stall'|'blocked'|'dead') so a condition
/// is announced on TRANSITION, not every 15-minute tick.
fn m6_task_watch(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS task_watch (
            job_id TEXT PRIMARY KEY,
            repo TEXT,
            last_head TEXT,
            stall_count INTEGER NOT NULL DEFAULT 0,
            last_state TEXT NOT NULL DEFAULT 'ok',
            updated_at INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

/// m7 (SRCQUEUE-001 + persistence increments, 2026-11-30): task_queue gains
/// the four-source plane (source/kind/dedup_key), the inline task body
/// (task_brief — dispatch reads the row, the external file is only a source
/// note) and the terminal timestamp (completed_at, stamped on done/failed).
/// `task_archive` mirrors the table plus archived_at for rows whose
/// terminal state is older than 24h (the queue-archive job moves them
/// inside one transaction). In-flight legacy rows get their brief backfilled
/// from the readable file; unreadable files stay NULL and dispatch falls
/// back to the path, so nothing breaks on a machine where /tmp is gone.
fn m7_queue_persistence(c: &Connection) -> Result<()> {
    for col in [
        "source TEXT NOT NULL DEFAULT 'user'",
        "kind TEXT",
        "dedup_key TEXT",
        "task_brief TEXT",
        "completed_at INTEGER",
    ] {
        add_column_if_missing(c, "task_queue", col)?;
    }
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_task_queue_dedup
             ON task_queue(dedup_key, status);
         CREATE TABLE IF NOT EXISTS task_archive (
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
            archived_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_task_archive_dedup
             ON task_archive(dedup_key, status);",
    )?;
    let pending: Vec<(String, String)> = {
        let mut st = c.prepare("SELECT id, task_file FROM task_queue WHERE task_brief IS NULL")?;
        let out = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    for (id, file) in pending {
        if let Ok(brief) = std::fs::read_to_string(&file) {
            if !brief.is_empty() {
                c.execute(
                    "UPDATE task_queue SET task_brief=?1 WHERE id=?2",
                    rusqlite::params![brief, id],
                )?;
            }
        }
    }
    Ok(())
}

/// RES-CAPS-001 v10: the task_queue carries capability requirements
/// parsed from the `[requires: …]` header. '[]' = no capability gate,
/// so legacy rows keep routing to any host (default-allow, same rule as
/// caps-less resources).
fn m10_queue_requires(c: &Connection) -> Result<()> {
    for table in ["task_queue", "task_archive"] {
        add_column_if_missing(c, table, "requires TEXT NOT NULL DEFAULT '[]'")?;
    }
    Ok(())
}

/// WEBHOOK-001 supplement v11: ci_check_pending — the delayed CI check
/// queue. Submissions arm a 1 h debounce timer per repo; the serve tick
/// sweeps due rows into sync_ci (poll path that needs no public address).
fn m11_ci_check_pending(c: &Connection) -> Result<()> {
    c.execute_batch(crate::queue::ci_pending_ddl())?;
    Ok(())
}

/// IROH-001 v12: iroh_endpoints — stable EndpointId (public key) per fleet
/// host. Identity rows live apart from the resources sampling face: probes
/// expire, identities persist.
fn m12_iroh_endpoints(c: &Connection) -> Result<()> {
    c.execute_batch(crate::iroh::endpoints_ddl())?;
    Ok(())
}

/// IROH-007 v13: iroh_endpoints.pinned — trust becomes an operator act.
/// Rows a heartbeat wrote before this version stay (history) but read as
/// pinned = 0, so they resolve to nothing and admit nobody until a pin
/// source (config `iroh_id`, FLEETD_IROH_TRUST, `fleetd iroh trust`) pins
/// them again.
fn m13_iroh_endpoint_pins(c: &Connection) -> Result<()> {
    add_column_if_missing(c, "iroh_endpoints", "pinned INTEGER NOT NULL DEFAULT 0")?;
    Ok(())
}

/// TOOLENV-001: recorded toolchain scans. One row per (host, tool) with the
/// version/path the scanner reported, so a seat can ask "does this node have
/// DevEco/Node/Python and which version" without re-probing the machine.
fn m14_tool_env(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS tool_env (
            host TEXT NOT NULL,
            tool TEXT NOT NULL,
            version TEXT NOT NULL DEFAULT '',
            path TEXT NOT NULL DEFAULT '',
            detail TEXT NOT NULL DEFAULT '',
            scanned_at INTEGER NOT NULL,
            PRIMARY KEY (host, tool)
        );",
    )?;
    Ok(())
}

/// CLAIM-REPO-001: the seat-scoped claim face filters candidates by
/// `repo = <seat>`; this composite index makes that walk an index search
/// (same shape as idx_task_queue_ready but repo-leading).
fn m15_task_queue_repo_index(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_task_queue_repo_ready
             ON task_queue(repo, status, priority, created_at);",
    )?;
    Ok(())
}

/// REVIEW-STALE-001 v16: when a job parks in `review`, stamp `review_at`.
/// The reclaim sweep requeues verdicts nobody passed within 24h; without a
/// stamp the sweep would have to guess review age from claim/heartbeat
/// times. Legacy review rows keep NULL and fall back to claimed_at.
fn m16_task_queue_review_at(c: &Connection) -> Result<()> {
    add_column_if_missing(c, "task_queue", "review_at INTEGER")?;
    Ok(())
}

/// SEAT-HOST-SPLIT-001: machine rows out of seats. Machines (fleet.toml
/// hosts) are hardware — their health lives in the loadgate/resources
/// plane, never as seats rows. The `executor='machine'` rows (imac,
/// openclaw, dev, cuihaitao, work-runner, istoreos) were registrations of
/// hosts in a table that must only hold seats: tmux sessions, containers,
/// processes that run agents.
fn m17_seats_machines_out(c: &Connection) -> Result<()> {
    c.execute("DELETE FROM seats WHERE executor = 'machine'", [])?;
    Ok(())
}

/// TRAY-HEALTH-001 v18: the seat-local working queue (the GMP two-level
/// model's lower half). One row per (seat, task) the seat currently holds:
/// the global task_queue claim is mirrored here as `pending`, progress
/// heartbeats move it to `running`, and only a settled global row moves it
/// to `done`/`expired`. Lives in store (not queue.rs) so the health faces
/// can read it without the queue module's write machinery.
fn m18_seat_queue(c: &Connection) -> Result<()> {
    c.execute_batch(crate::seatqueue::ddl())?;
    Ok(())
}

/// RELAY-PULL-ACK-001: pull dispatches carry their handout time so a
/// response lost in transit (or a ship that died mid-exit) is reclaimed
/// back to `pending-pull` instead of sitting at `dispatched` forever.
/// NULL = not outstanding (never handed out, or handed out and launched).
fn m19_tasks_dispatched_at(c: &Connection) -> Result<()> {
    add_column_if_missing(c, "tasks", "dispatched_at INTEGER")?;
    // Rows handed out before the stamp existed cannot age against a
    // horizon they don't have — stamp them at migration time so they
    // reclaim on the fleet's beats one horizon after the upgrade.
    c.execute(
        "UPDATE tasks SET dispatched_at = CAST(strftime('%s','now') AS INTEGER)
         WHERE state = 'dispatched' AND dispatched_at IS NULL",
        [],
    )?;
    Ok(())
}

/// AGENT-F2: the relay tasks table carries exec requests beside agent
/// tasks — `kind` splits the two shapes, `payload` holds the typed exec
/// request JSON ({cmd, workdir, timeout_secs, collect}), `result` the
/// ship's structured answer ({exit, stdout_tail, stderr_tail, dur_ms,
/// bundle}). NULL kind = legacy agent-task row (backfill keeps reads
/// COALESCE'd anyway).
fn m20_tasks_exec(c: &Connection) -> Result<()> {
    add_column_if_missing(c, "tasks", "kind TEXT")?;
    add_column_if_missing(c, "tasks", "payload TEXT")?;
    add_column_if_missing(c, "tasks", "result TEXT")?;
    Ok(())
}

/// JOB-PAYLOAD v9: the dispatches table carries the parsed env/data halves
/// of the job payload trio as JSON (observability + machine consumption).
/// NULL = the task book declared no trio (legacy shape).
fn m9_dispatch_payload(c: &Connection) -> Result<()> {
    for col in ["env_spec TEXT", "data_spec TEXT"] {
        add_column_if_missing(c, "dispatches", col)?;
    }
    Ok(())
}

/// LOADGUARD-001 v8: water-level sample history. Raw rows keep 24 h,
/// hourly rollups keep 7 d (retention enforced by store::loadsample on
/// every write, not by the schema).
fn m8_load_samples(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS load_samples (
            host TEXT NOT NULL,
            sampled_at INTEGER NOT NULL,
            cpu_pct REAL NOT NULL,
            mem_pct REAL NOT NULL,
            disk_pct REAL NOT NULL,
            gate TEXT NOT NULL DEFAULT 'open'
        );
        CREATE INDEX IF NOT EXISTS idx_load_samples_host_time
            ON load_samples(host, sampled_at);
        CREATE TABLE IF NOT EXISTS load_samples_hourly (
            host TEXT NOT NULL,
            hour_ts INTEGER NOT NULL,
            cpu_avg REAL NOT NULL,
            cpu_max REAL NOT NULL,
            mem_avg REAL NOT NULL,
            mem_max REAL NOT NULL,
            disk_avg REAL NOT NULL,
            disk_max REAL NOT NULL,
            PRIMARY KEY (host, hour_ts)
        );",
    )?;
    Ok(())
}

/// Repair queue tables previously restored using the pre-v16 schema.
fn m21_queue_snapshot_counter(c: &Connection) -> Result<()> {
    m15_task_queue_repo_index(c)?;
    m16_task_queue_review_at(c)?;
    crate::queue::install_write_counter(c)?;
    set_meta(c, "queue_snapshot_writes_base", "0")
}

/// v22: seats gains `machine` — the registered host name of the machine the
/// seat runs on (FLEET-FLEETVIEW-001, 2026-12-04: "which machines run how
/// many tasks" had no answer in the ledger). Backfilled with this machine's
/// own host name: every row of a ledger was written here, so the local
/// host is the only fact this migration can assert. Rows written after the
/// backfill without a value (gate/executor inserts) stay NULL and read as
/// their ledger's owner at the aggregation site.
fn m22_seat_machine(c: &Connection) -> Result<()> {
    add_column_if_missing(c, "seats", "machine TEXT")?;
    c.execute(
        "UPDATE seats SET machine = ?1 WHERE machine IS NULL OR machine = ''",
        rusqlite::params![fleetd_core::topology::hostname()],
    )?;
    Ok(())
}

/// The ordered migration list. New schema changes append entries with
/// version = previous + 1; existing entries are frozen history.
static MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        description: "baseline tables (tasks/seats/jobs/job_runs/events/dispatches/presence/memory)",
        up: m1_baseline,
    },
    Migration {
        version: 2,
        description: "seats: seat-control gate (stopped_by/stopped_at) + executor dimension",
        up: m2_seat_gate,
    },
    Migration {
        version: 3,
        description: "dispatches: adversarial review gate (state/acceptance/evidence_path/review_note/reject_count) + legacy backfill",
        up: m3_dispatch_gate,
    },
    Migration {
        version: 4,
        description: "events: note column for gate notifications",
        up: m4_event_note,
    },
    Migration {
        version: 5,
        description: "task_queue: global task queue (exclusive claim, priority, reclaim)",
        up: m5_task_queue,
    },
    Migration {
        version: 6,
        description: "task_watch: per-task watchdog state (progress head, stall count)",
        up: m6_task_watch,
    },
    Migration {
        version: 7,
        description: "task_queue: four-source columns (source/kind/dedup_key) + inline \
                      task_brief + completed_at; task_archive table",
        up: m7_queue_persistence,
    },
    Migration {
        version: 8,
        description: "load_samples: water-level history + hourly rollups (LOADGUARD-001)",
        up: m8_load_samples,
    },
    Migration {
        version: 9,
        description: "dispatches: env_spec/data_spec JSON columns (JOB-PAYLOAD trio)",
        up: m9_dispatch_payload,
    },
    Migration {
        version: 10,
        description: "task_queue: requires JSON column (RES-CAPS-001 capability routing)",
        up: m10_queue_requires,
    },
    Migration {
        version: 11,
        description: "ci_check_pending: delayed CI check queue (WEBHOOK-001 supplement)",
        up: m11_ci_check_pending,
    },
    Migration {
        version: 12,
        description: "iroh_endpoints: EndpointId <-> host identity map (IROH-001)",
        up: m12_iroh_endpoints,
    },
    Migration {
        version: 13,
        description: "iroh_endpoints: pinned trust flag; heartbeat claims no longer write rows (IROH-007)",
        up: m13_iroh_endpoint_pins,
    },
    Migration {
        version: 14,
        description: "tool_env: recorded toolchain scans per host (TOOLENV-001)",
        up: m14_tool_env,
    },
    Migration {
        version: 15,
        description: "task_queue: (repo, status, priority, created_at) index for the repo-scoped claim face (CLAIM-REPO-001)",
        up: m15_task_queue_repo_index,
    },
    Migration {
        version: 16,
        description: "task_queue: review_at stamp so stale review verdicts reclaim (REVIEW-STALE-001)",
        up: m16_task_queue_review_at,
    },
    Migration {
        version: 17,
        description: "seats: machine rows out — hosts live in loadgate/resources, not seats (SEAT-HOST-SPLIT-001)",
        up: m17_seats_machines_out,
    },
    Migration {
        version: 18,
        description: "seat_queue: per-seat local working queue (pull state, progress, eta, heartbeat) for the health model (TRAY-HEALTH-001)",
        up: m18_seat_queue,
    },
    Migration {
        version: 19,
        description: "tasks: dispatched_at stamp so lost-response pull dispatches reclaim (RELAY-PULL-ACK-001)",
        up: m19_tasks_dispatched_at,
    },
    Migration {
        version: 20,
        description: "tasks: kind/payload/result columns for exec requests (AGENT-F2)",
        up: m20_tasks_exec,
    },
    Migration {
        version: 21,
        description: "task_queue: persistent write counter for snapshots",
        up: m21_queue_snapshot_counter,
    },
    Migration {
        version: 22,
        description: "seats: machine column (FLEET-FLEETVIEW-001 seat-to-machine map)",
        up: m22_seat_machine,
    },
];

fn ensure_meta_table(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );",
    )?;
    Ok(())
}

/// True when the meta table exists (a database predating the versioning
/// framework has no meta table at all).
fn has_meta_table(c: &Connection) -> Result<bool> {
    Ok(c.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta'",
        [],
        |_| Ok(true),
    )
    .optional()?
    .unwrap_or(false))
}

/// Read one meta value.
pub fn get_meta(c: &Connection, key: &str) -> Result<Option<String>> {
    let mut st = c.prepare("SELECT value FROM meta WHERE key = ?1")?;
    Ok(st
        .query_row(rusqlite::params![key], |r| r.get(0))
        .optional()?)
}

/// Write one meta value (upsert).
pub fn set_meta(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT INTO meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )?;
    Ok(())
}

/// The database's current schema version. A database without the meta table
/// reads as 0 (legacy, pre-versioning); a meta row that fails to parse also
/// reads as 0 so the migration list replays from the top (column migrations
/// are presence-guarded, so replaying them over an already-migrated database
/// is harmless).
pub fn schema_version(c: &Connection) -> Result<i64> {
    if !has_meta_table(c)? {
        return Ok(0);
    }
    Ok(get_meta(c, META_SCHEMA_VERSION)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0))
}

/// One applied migration as recorded in the `schema_history` meta value.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MigrationRecord {
    pub version: i64,
    pub description: String,
    pub applied_at: i64,
}

/// The database's migration history (empty for legacy databases).
pub fn schema_history(c: &Connection) -> Result<Vec<MigrationRecord>> {
    let Some(raw) = get_meta(c, META_SCHEMA_HISTORY)? else {
        return Ok(Vec::new());
    };
    serde_json::from_str(&raw).context("schema_history meta value is not valid JSON")
}

fn append_history(c: &Connection, version: i64, description: &str, applied_at: i64) -> Result<()> {
    let mut history = schema_history(c)?;
    history.push(MigrationRecord {
        version,
        description: description.to_string(),
        applied_at,
    });
    set_meta(c, META_SCHEMA_HISTORY, &serde_json::to_string(&history)?)?;
    Ok(())
}

/// The upgrade loop, generic over the migration list so tests can drive
/// failure/rollback scenarios with synthetic migrations. Each migration runs
/// in one transaction with its version stamp and history append; a failure
/// anywhere rolls the database back to the previous version. A database
/// newer than SCHEMA_VERSION is refused outright — downgrading is not
/// supported (old binaries must not read schemas they don't know).
fn run_migrations(c: &Connection, migrations: &[Migration]) -> Result<()> {
    ensure_meta_table(c)?;
    let current = schema_version(c)?;
    if current > SCHEMA_VERSION {
        return Err(SchemaNewer {
            current,
            supported: SCHEMA_VERSION,
        }
        .into());
    }
    for m in migrations.iter().filter(|m| m.version > current) {
        let tx = c.unchecked_transaction()?;
        (m.up)(&tx).with_context(|| {
            format!(
                "migration v{} ({}) failed; database left at v{current}",
                m.version, m.description
            )
        })?;
        set_meta(&tx, META_SCHEMA_VERSION, &m.version.to_string())?;
        append_history(&tx, m.version, m.description, now_secs())?;
        tx.commit()?;
    }
    Ok(())
}

/// Bring the database up to SCHEMA_VERSION (upgrade only, never down).
pub fn migrate(c: &Connection) -> Result<()> {
    run_migrations(c, MIGRATIONS)
}

/// Read-only schema report for `fleetd db info`. Deliberately no migrate:
/// the point of this face is reporting exactly the state open() would
/// refuse — legacy and too-new databases included.
pub struct DbSchemaInfo {
    pub db_version: i64,
    pub has_meta: bool,
    pub history: Vec<MigrationRecord>,
}

pub fn db_schema_info(c: &Connection) -> Result<DbSchemaInfo> {
    let has_meta = has_meta_table(c)?;
    let history = if has_meta {
        schema_history(c)?
    } else {
        Vec::new()
    };
    Ok(DbSchemaInfo {
        db_version: schema_version(c)?,
        has_meta,
        history,
    })
}

/// Verdict of an event against the seat's in-flight dispatch baseline.
/// Pure classification moved to fleetd_core::verdict (2026-11-27 crate split).

/// Seat-control gate: a disabled seat must be skipped by every auto-start
/// path (idle-watch, fire, agent heartbeat, patrol resume). Set by
/// `seat stop`/`seat disable`, cleared only by `seat enable`.
pub fn is_disabled(c: &Connection, seat: &str) -> Result<bool> {
    let mut st = c.prepare("SELECT status FROM seats WHERE seat = ?1")?;
    let status: Option<String> = st.query_row([seat], |r| r.get(0)).optional()?;
    Ok(status.as_deref() == Some("disabled"))
}

/// Write the gate without touching the session/process (soft stop).
pub fn set_gate(c: &Connection, seat: &str, disabled: bool, by: &str) -> Result<()> {
    let status = if disabled { "disabled" } else { "idle" };
    let now = chrono::Utc::now().timestamp();
    c.execute(
        "UPDATE seats SET status = ?2, stopped_by = ?3, stopped_at = ?4, updated_at = ?4
         WHERE seat = ?1",
        rusqlite::params![seat, status, by, now],
    )?;
    // ensure row exists even if the seat was never seen before
    c.execute(
        "INSERT OR IGNORE INTO seats (seat, cwd, status, stopped_by, stopped_at, updated_at)
         VALUES (?1, '', ?2, ?3, ?4, ?4)",
        rusqlite::params![seat, status, by, now],
    )?;
    Ok(())
}

/// Register a seat's executor dimension (FLEETD-EXECUTOR-001): which
/// environment actually runs the agent process (tmux / container / native /
/// vm). Unknown names are rejected here so the wire enum stays closed; the
/// row is created when the seat was never seen (registration may precede the
/// first tmux session).
pub fn set_executor(c: &Connection, seat: &str, executor: &str) -> Result<()> {
    let kind = fleetd_core::executor::Executor::from_str(executor)
        .with_context(|| format!("unknown executor: {executor} (tmux/container/native/vm)"))?;
    let now = chrono::Utc::now().timestamp();
    c.execute(
        "UPDATE seats SET executor = ?2, updated_at = ?3 WHERE seat = ?1",
        rusqlite::params![seat, kind.as_str(), now],
    )?;
    c.execute(
        "INSERT OR IGNORE INTO seats (seat, cwd, status, executor, updated_at)
         VALUES (?1, '', 'idle', ?2, ?3)",
        rusqlite::params![seat, kind.as_str(), now],
    )?;
    Ok(())
}

/// Stamp which machine a seat runs on (FLEET-FLEETVIEW-001): bootstrap and
/// fire call this with the local registered host name — the machine
/// executing the call owns the seat from then on. A seat with no row yet
/// is left alone (fire against a never-bootstrapped seat must not invent
/// a seats row); such rows read as their ledger's owner at the map site.
pub fn set_machine(c: &Connection, seat: &str, machine: &str) -> Result<()> {
    c.execute(
        "UPDATE seats SET machine = ?2 WHERE seat = ?1",
        rusqlite::params![seat, machine],
    )?;
    Ok(())
}

/// Bootstrap row write (SEAT-FEED-B1): create the seat row, or — when one
/// already exists, which is every seat a migration touches — flip the
/// executor and refresh cwd/updated_at in the same statement, leaving
/// operational status alone. The stream bootstrap used a plain INSERT OR
/// IGNORE here, which on an existing row (executor 'tmux' since the seat
/// was first seen) did nothing at all: `bootstrap --stream` reported
/// success while the seat kept running on the tmux dimension (found live
/// migrating falcon/beacon/croupier, the kode migration hit it first).
/// The tmux bootstrap deliberately keeps create-if-missing — re-running it
/// over a stream seat must not silently downgrade the executor.
pub fn upsert_seat_executor(
    c: &Connection,
    seat: &str,
    cwd: &str,
    executor: &str,
) -> Result<()> {
    fleetd_core::executor::Executor::from_str(executor)
        .with_context(|| format!("unknown executor: {executor} (tmux/container/native/vm/stream)"))?;
    let now = chrono::Utc::now().timestamp();
    c.execute(
        "INSERT INTO seats (seat, cwd, status, executor, updated_at)
         VALUES (?1, ?2, 'idle', ?3, ?4)
         ON CONFLICT(seat) DO UPDATE SET
           cwd = excluded.cwd, executor = excluded.executor,
           updated_at = excluded.updated_at",
        rusqlite::params![seat, cwd, executor, now],

    )?;
    Ok(())
}

/// A seat's executor; tmux when the seat has no row (workspace-scan seats
/// default to tmux, per the ticket). Never errors on a missing seat.
pub fn executor_of(c: &Connection, seat: &str) -> Result<String> {
    let mut st = c.prepare("SELECT executor FROM seats WHERE seat = ?1")?;
    let ex: Option<String> = st.query_row([seat], |r| r.get(0)).optional()?;
    Ok(ex.unwrap_or_else(|| {
        fleetd_core::executor::Executor::default()
            .as_str()
            .to_string()
    }))
}

/// seat → executor map for fleet-wide faces (/v1/fleet, `fleetd fleet`).
/// Rows absent from seats read as tmux at the call site.
pub fn executor_map(c: &Connection) -> Result<std::collections::HashMap<String, String>> {
    let mut st = c.prepare("SELECT seat, executor FROM seats")?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .and_then(|m| m.collect::<std::result::Result<Vec<_>, _>>())?;
    Ok(rows.into_iter().collect())
}

/// In-flight dispatch for a seat (tag + baseline), if any.
pub fn inflight(c: &Connection, seat: &str) -> Result<Option<(i64, String, Option<String>)>> {
    // id DESC as the tiebreak: two rows can share one fired_at second
    // (a review_failed reopen and a fresh dispatch in the same second),
    // and without it the newest row wins only by insertion luck — the
    // stop event then closed the OLD row and left the new one active.
    let mut st = c.prepare(
        "SELECT id, tag, baseline_head FROM dispatches
         WHERE seat=?1 AND finished_at IS NULL
         ORDER BY fired_at DESC, id DESC LIMIT 1",
    )?;
    let row = st
        .query_row(rusqlite::params![seat], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .optional()?;
    Ok(row)
}

/// Kinds that carry a terminal state worth classifying a dispatch against.
/// notification/compact are observational — they must NOT close a dispatch.
/// pane_died (FLEETD-TMUXHOOK-001, the tmux death hook) is observational
/// too: it records the fact that a seat's pane exited, but whether that
/// seat's work actually completed stays with the presence reconcile layer,
/// which reads tmux ground truth instead of trusting the event.
pub fn is_terminal_kind(kind: &str) -> bool {
    matches!(
        kind,
        "stop" | "session_end" | "subagent_stop" | "teammate_idle"
    )
}

/// The newest dispatch row of a seat, closed or not — what a callback
/// (CLI-002) reports alongside the verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchSummary {
    pub id: i64,
    pub tag: String,
    pub state: String,
    pub outcome: Option<String>,
    pub fired_at: i64,
    pub finished_at: Option<i64>,
}

pub fn latest_dispatch(c: &Connection, seat: &str) -> Result<Option<DispatchSummary>> {
    let row = c
        .query_row(
            "SELECT id, tag, state, outcome, fired_at, finished_at FROM dispatches
             WHERE seat=?1 ORDER BY fired_at DESC, id DESC LIMIT 1",
            rusqlite::params![seat],
            |r| {
                Ok(DispatchSummary {
                    id: r.get(0)?,
                    tag: r.get(1)?,
                    state: r.get(2)?,
                    outcome: r.get(3)?,
                    fired_at: r.get(4)?,
                    finished_at: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// One attempt's row (DISPATCH-ATTEMPT-001): seat-scoped and still open.
/// A late or replayed stop whose attempt is already finished (or belongs
/// to another seat) finds nothing here and closes nothing — the result
/// lands exactly once, on its own row.
pub fn attempt_inflight(
    c: &Connection,
    seat: &str,
    id: i64,
) -> Result<Option<(i64, String, Option<String>)>> {
    let mut st = c.prepare(
        "SELECT id, tag, baseline_head FROM dispatches
         WHERE id=?1 AND seat=?2 AND finished_at IS NULL
         ORDER BY id DESC LIMIT 1",
    )?;
    let row = st
        .query_row(rusqlite::params![id, seat], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get(2)?))
        })
        .optional()?;
    Ok(row)
}

/// One dispatch row by id, any state (DISPATCH-ATTEMPT-001): the callback
/// payload reports the row the event's attempt actually closed — not the
/// seat's newest row, which a late stop has no business claiming.
pub fn dispatch_by_id(c: &Connection, id: i64) -> Result<Option<DispatchSummary>> {
    let row = c
        .query_row(
            "SELECT id, tag, state, outcome, fired_at, finished_at FROM dispatches
             WHERE id=?1",
            rusqlite::params![id],
            |r| {
                Ok(DispatchSummary {
                    id: r.get(0)?,
                    tag: r.get(1)?,
                    state: r.get(2)?,
                    outcome: r.get(3)?,
                    fired_at: r.get(4)?,
                    finished_at: r.get(5)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

/// Ingest the event, classify against the in-flight dispatch, close it out.
/// Returns the verdict (also stored on the event row). Observational kinds
/// (notification/compact) are recorded but leave the dispatch open.
/// A Completed verdict no longer lands as done directly (FLEETD-GATE-001):
/// the gate function decides between direct-done (self-check tasks) and the
/// adversarial `review` state where a checker must pass it with evidence.
pub fn ingest(c: &Connection, ev: &SeatEvent) -> Result<Verdict> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let terminal = is_terminal_kind(&ev.kind);
    // Only classify when the event is terminal AND we have a baseline.
    let target: Option<(i64, String, Option<String>)> = if terminal {
        // Attempt-bound when the event carries its dispatch row (the
        // stream runner stamps it); legacy hooks without one keep the
        // newest-in-flight attribution.
        match ev.attempt {
            Some(id) => attempt_inflight(c, &ev.seat, id)?,
            None => inflight(c, &ev.seat)?,
        }
    } else {
        None
    };
    let baseline: Option<String> = target.as_ref().and_then(|(_, _, b)| b.clone());
    let verdict = if terminal {
        classify(baseline.as_deref(), ev.head.as_deref(), ev.dirty)
    } else {
        Verdict::Untracked // recorded with kind, never closes a dispatch
    };
    c.execute(
        "INSERT INTO events(ts,seat,head,open_count,dirty_count,kind,verdict)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        rusqlite::params![
            ts,
            ev.seat,
            ev.head,
            ev.open,
            ev.dirty,
            ev.kind,
            verdict.as_str()
        ],
    )?;
    // Only terminal events close the in-flight dispatch. Observational kinds
    // (notification/session_start/compact) are recorded but leave it open.
    // Closed by id (not by seat-wide WHERE): a re-opened review_failed row
    // must be the exact row this verdict was classified against.
    if let Some((id, tag, _)) = target {
        close_dispatch(c, id, &tag, verdict, ev, ts)?;
    }
    // L4: a fresh infra_down row fans out to ntfy, best effort (notify.rs).
    if ev.kind == "infra_down" {
        crate::notify::push_down(&ev.seat, ts);
    }
    Ok(verdict)
}

/// Apply the gate to a terminal verdict against one dispatch row.
/// Non-Completed verdicts keep the legacy close semantics (finished with
/// their outcome; state='done' means merely "closed" — progress stats still
/// split by outcome, so a stalled close never counts as completed work).
fn close_dispatch(
    c: &Connection,
    id: i64,
    tag: &str,
    verdict: Verdict,
    ev: &SeatEvent,
    ts: i64,
) -> Result<()> {
    // Exactly-once close (DISPATCH-ATTEMPT-001): a second terminal event on
    // the same attempt (Stop + SessionEnd, or a replay racing another
    // ingest) must not run the gate twice — it finds the row closed and
    // records only its event row.
    let already: Option<Option<i64>> = c
        .query_row(
            "SELECT finished_at FROM dispatches WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    if already.flatten().is_some() {
        return Ok(());
    }
    // GATE-SPEC-SNAPSHOT-001: the acceptance the row recorded at dispatch
    // is the gate's basis — never the task file as it exists at stop time
    // (a book edited after dispatch cannot downgrade its own gate). Inline
    // tags carry their text inside the ledger itself, so a legacy row
    // without the column can still be classified from the immutable tag;
    // anything else without a trusted snapshot keeps review and says so.
    let snapshot_raw = dispatch_acceptance(c, id)?;
    let snapshot = snapshot_raw
        .as_deref()
        .and_then(fleetd_core::gate::Acceptance::parse)
        .or_else(|| tag_is_inline(tag).then(|| task_spec_for_tag(tag).acceptance));
    let (decision, untrusted) = if verdict == Verdict::Completed {
        match snapshot {
            Some(a) => (
                fleetd_core::gate::gate(
                    verdict,
                    &fleetd_core::gate::TaskSpec {
                        acceptance: a,
                        ..Default::default()
                    },
                ),
                false,
            ),
            // No trusted declaration: keep review — the safe gate.
            None => (fleetd_core::gate::GateDecision::EnterReview, true),
        }
    } else {
        (fleetd_core::gate::GateDecision::Reject, false)
    };
    match decision {
        fleetd_core::gate::GateDecision::DirectDone => {
            c.execute(
                "UPDATE dispatches SET finished_at=?1, outcome=?2, head_at_finish=?3,
                 open_at_finish=?4, dirty_at_finish=?5, state='done',
                 acceptance=?6 WHERE id=?7",
                rusqlite::params![
                    ts,
                    verdict.as_str(),
                    ev.head,
                    ev.open,
                    ev.dirty,
                    fleetd_core::gate::Acceptance::SelfCheck.as_str(),
                    id
                ],
            )?;
        }
        fleetd_core::gate::GateDecision::EnterReview => {
            // Keep the recorded declaration as it stands (NULL stays NULL,
            // an unknown mode stays visible) — the stop never rewrites the
            // snapshot from the live file (GATE-SPEC-SNAPSHOT-001).
            let acceptance_out = match snapshot {
                Some(a) => Some(a.as_str().to_string()),
                None => snapshot_raw.clone(),
            };
            c.execute(
                "UPDATE dispatches SET finished_at=?1, outcome=?2, head_at_finish=?3,
                 open_at_finish=?4, dirty_at_finish=?5, state='review',
                 acceptance=?6 WHERE id=?7",
                rusqlite::params![
                    ts,
                    verdict.as_str(),
                    ev.head,
                    ev.open,
                    ev.dirty,
                    acceptance_out,
                    id
                ],
            )?;
            // Gate notification into the event chain: the orchestrator board
            // (and review list) picks review_pending up from here.
            let note = match (untrusted, snapshot) {
                (true, _) => Some(format!(
                    "dispatch {id} awaits review: no trusted acceptance snapshot (GATE-SPEC-SNAPSHOT-001)"
                )),
                (false, Some(fleetd_core::gate::Acceptance::UserVerify)) => Some(
                    "user-verify required: dispatch awaits the user's personal check".to_string(),
                ),
                (false, _) => Some(format!("dispatch {id} awaits adversarial review")),
            };
            record_event(
                c,
                &ev.seat,
                "review_pending",
                ev.head.as_deref(),
                note.as_deref(),
            )?;
        }
        fleetd_core::gate::GateDecision::Reject => {
            c.execute(
                "UPDATE dispatches SET finished_at=?1, outcome=?2, head_at_finish=?3,
                 open_at_finish=?4, dirty_at_finish=?5, state='done' WHERE id=?6",
                rusqlite::params![ts, verdict.as_str(), ev.head, ev.open, ev.dirty, id],
            )?;
        }
    }
    Ok(())
}

/// The acceptance string recorded on a dispatch row at dispatch time
/// (GATE-SPEC-SNAPSHOT-001): the gate classifies against this snapshot.
/// None = no trusted declaration (a row recorded before the column
/// existed, or an unknown mode string).
fn dispatch_acceptance(c: &Connection, id: i64) -> Result<Option<String>> {
    let a: Option<Option<String>> = c
        .query_row(
            "SELECT acceptance FROM dispatches WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(a.flatten())
}

/// True when a dispatch tag IS the task text (natural-language dispatches
/// paste the whole brief as the tag): any gate or trio declaration in it
/// means so. False = the tag names a task file (GATE-002's checker reads
/// the text differently in each case).
pub fn tag_is_inline(tag: &str) -> bool {
    // any trio/acceptance/verify declaration in the tag means the tag IS the text
    fleetd_core::gate::parse_acceptance(tag).is_some()
        || !fleetd_core::gate::parse_verify(tag).is_empty()
        || !fleetd_core::job::declared_keys(tag).is_empty()
}

/// One `tasks` row as the job status face reads it (BOARD-R1): the row
/// `record_dispatch_row` writes when a dispatch prints
/// `LEDGER id=<id> host=... state=dispatched`. (Not the dashboard's
/// `dispatches`-table row — that one keeps the name `DispatchRow`.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    pub id: String,
    pub host: String,
    pub repo: String,
    pub task_file: String,
    pub state: String,
    pub created_at: i64,
    /// Set by whichever closer face stamped the row; dispatch rows in the
    /// wild are often left 'dispatched' (the orphan case, BOARD-R3).
    pub finished_at: Option<i64>,
    /// Relay exec requests share the table with kind='exec'; dispatch
    /// rows carry NULL here.
    pub kind: Option<String>,
}

/// The `tasks` row a `LEDGER id=` pointed at. None: no such id.
pub fn task_row(c: &Connection, id: &str) -> Result<Option<TaskRow>> {
    let mut stmt = c.prepare(
        "SELECT id, host, repo, task_file, state, created_at, finished_at, kind
         FROM tasks WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map([id], |r| {
        Ok(TaskRow {
            id: r.get(0)?,
            host: r.get(1)?,
            repo: r.get(2)?,
            task_file: r.get(3)?,
            state: r.get(4)?,
            created_at: r.get(5)?,
            finished_at: r.get(6)?,
            kind: r.get(7)?,
        })
    })?;
    match rows.next() {
        Some(Ok(row)) => Ok(Some(row)),
        Some(Err(e)) => Err(e.into()),
        None => Ok(None),
    }
}

/// BOARD-R3: `tasks` rows still state='dispatched' whose launch date is at
/// least `grace_secs` behind `now`, oldest first, capped at `limit` (the
/// reconcile probe costs one round trip per row — the cap keeps a 300-row
/// orphan backlog from turning one 30 s tick into an ssh storm; the next
/// tick picks up where this one stopped).
pub fn stale_task_rows(c: &Connection, now: i64, grace_secs: i64, limit: u32) -> Result<Vec<TaskRow>> {
    let mut stmt = c.prepare(
        "SELECT id, host, repo, task_file, state, created_at, finished_at, kind
         FROM tasks
         WHERE state = 'dispatched' AND created_at <= ?1 AND (kind IS NULL OR kind != 'exec')
         ORDER BY created_at ASC
         LIMIT ?2",
    )?;
    let cutoff = now.saturating_sub(grace_secs);
    let rows = stmt.query_map([cutoff, limit as i64], |r| {
        Ok(TaskRow {
            id: r.get(0)?,
            host: r.get(1)?,
            repo: r.get(2)?,
            task_file: r.get(3)?,
            state: r.get(4)?,
            created_at: r.get(5)?,
            finished_at: r.get(6)?,
            kind: r.get(7)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// Stamp one `tasks` row done. True when a row actually flipped: the
/// `state='dispatched'` guard makes the close exactly-once (BOARD-R3's
/// callback and the reconcile reaper can race the same row — the second
/// arrival finds nothing to do and reports that).
pub fn close_task_done(c: &Connection, id: &str, now: i64) -> Result<bool> {
    let n = c.execute(
        "UPDATE tasks SET state='done', finished_at=?2 WHERE id=?1 AND state='dispatched'",
        rusqlite::params![id, now],
    )?;
    Ok(n > 0)
}

/// BOARD-R3 reconcile pass: close dispatched task rows whose seat log on
/// the named host has gone quiet for `idle_secs` — headless `claude -p`
/// turns exit silently, so the launcher's done-callback (the fast path)
/// has a reaper fallback with the same shape as the machines reaper.
/// The probe unit is the (host, repo) pair, not the row: every dispatch of
/// a repo writes the same `fleetd-<repo>.log`, so one stat answers for the
/// whole group and a 300-row backlog costs ~10 probes, not 300. A quiet
/// group log closes every dispatched row of that group older than the
/// window (the log belongs to the group's latest run; quiet means the repo
/// seat is idle and the history rows are runs that already ended). No
/// signal never closes: an unknown host, an unreachable host, a missing
/// log or an unreadable mtime all leave the rows for a later pass — except
/// rows past `hard_age_secs` (DASH-TRUTH-001 ③): an unsignalled row that
/// old is a dead dispatch by definition, a live turn never runs two days,
/// and leaving it open made the eternal backlog the board counted as
/// in-flight. At most `limit` rows are scanned per call (probe count ≤
/// distinct groups).
/// Closed rows are stamped 'skipped' (DASH-TRUTH-001 ③) — the reaper never
/// saw a finish report, so it must not write 'done'. Returns the closed
/// row ids.
pub fn close_stale_tasks(
    c: &Connection,
    hosts: &[fleetd_core::config::Host],
    now: i64,
    idle_secs: u64,
    hard_age_secs: i64,
    limit: u32,
) -> Result<Vec<String>> {
    let rows = stale_task_rows(c, now, idle_secs as i64, limit)?;
    // Group candidates by the log they share, keeping each row's launch
    // date — the hard-age fallback needs it when the group has no signal.
    let mut groups: Vec<(String, String, Vec<(String, i64)>)> = Vec::new(); // (host, repo, (id, created_at))
    for row in rows {
        match groups.iter_mut().find(|(h, r, _)| h == &row.host && r == &row.repo) {
            Some((_, _, ids)) => ids.push((row.id, row.created_at)),
            None => groups.push((row.host, row.repo, vec![(row.id, row.created_at)])),
        }
    }
    let mut closed = Vec::new();
    // DASH-TRUTH-001 ③: "no signal never closes" left an eternal backlog —
    // rows dispatched to a host the probe cannot answer (work-runner's 30
    // rows while the ship was down) survived every pass. A row past the
    // hard age is dead by any operator standard: a live turn never runs
    // two days. Unsignalled groups older than that close as skipped; the
    // young ones stay for a later pass, unchanged.
    let hard_cutoff = now.saturating_sub(hard_age_secs);
    let mut hard_close =
        |ids: &[(String, i64)], closed: &mut Vec<String>| -> Result<()> {
            for (id, created_at) in ids {
                if *created_at <= hard_cutoff && close_task_skipped(c, id, now)? {
                    closed.push(id.clone());
                }
            }
            Ok(())
        };
    for (host_name, repo, ids) in groups {
        let Some(host) = hosts.iter().find(|h| h.name == host_name) else {
            hard_close(&ids, &mut closed)?;
            continue;
        };
        let log = fleetd_core::jobstatus::remote_log_path(&host.scratch_dir(), &repo);
        let out = match fleetd_core::hostexec::run(
            host,
            &fleetd_core::jobstatus::probe_command(&host.os, &log),
            15,
        ) {
            Ok(out) => out,
            Err(_) => {
                hard_close(&ids, &mut closed)?; // unreachable: age decides
                continue;
            }
        };
        let sample =
            fleetd_core::jobstatus::parse_probe(&host.os, &out.stdout, now.max(0) as u64);
        // A missing or unreadable log carries no age — the third no-signal
        // shape, and the common one in the field (scratch cleanup deletes
        // the logs long before the rows close). Same rule as an
        // unreachable host: past the hard age the row is dead, younger
        // rows wait for a later pass.
        if sample.age_secs.is_none() {
            hard_close(&ids, &mut closed)?;
            continue;
        }
        if !fleetd_core::jobstatus::log_is_quiet(&sample, idle_secs) {
            continue;
        }
        for (id, _) in ids {
            if close_task_skipped(c, &id, now)? {
                closed.push(id);
            }
        }
    }
    Ok(closed)
}

/// DASH-TRUTH-001 ③: the reaper's close is a skip, not a done. The row
/// never reported finishing — a launch date past the horizon and a quiet
/// log are the definition of a dead dispatch — and stamping it 'done'
/// made the board's done history carry rows that never finished. 'done'
/// stays the launcher callback's word (close_task_done); the reaper says
/// 'skipped'. Same exactly-once guard: only a 'dispatched' row flips.
pub fn close_task_skipped(c: &Connection, id: &str, now: i64) -> Result<bool> {
    let n = c.execute(
        "UPDATE tasks SET state='skipped', finished_at=?2 WHERE id=?1 AND state='dispatched'",
        rusqlite::params![id, now],
    )?;
    Ok(n > 0)
}

/// BOARD-R4: the most recent still-open (`dispatched`) tasks row for a
/// repo, as `(id, created_at)`. After BOARD-R3 every open row is a job
/// that is genuinely flying (or awaiting its quiet-window close), so this
/// is the "already in flight" signal the same-repo dispatch gate refuses
/// on. None = the repo has nothing open.
pub fn active_task_for_repo(c: &Connection, repo: &str) -> Result<Option<(String, i64)>> {
    c.query_row(
        "SELECT id, created_at FROM tasks WHERE repo = ?1 AND state = 'dispatched' \
         ORDER BY created_at DESC LIMIT 1",
        [repo],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )
    .map(Some)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        e => Err(e.into()),
    })
}

/// Resolve the task text behind a dispatch tag: the tag itself when it
/// looks like inline task text (carries declarations or many words), else a
/// task file on disk (seat fire / relay queue pass full paths), else a bare
/// task-file name under `~/.fleetd/tasks/` and then the legacy hermes
/// scratch dir (`paths::task_file_paths`). None = nothing readable.
pub fn task_text_for_tag(tag: &str) -> Option<String> {
    if tag_is_inline(tag) {
        return Some(tag.to_string());
    }
    let mut candidates = vec![std::path::PathBuf::from(tag.trim())];
    candidates.extend(fleetd_core::paths::task_file_paths(tag));
    for path in &candidates {
        if path.is_file() {
            if let Ok(text) = std::fs::read_to_string(path) {
                return Some(text);
            }
        }
    }
    None
}

/// Resolve the TaskSpec for a dispatch tag. The tag may carry an inline
/// `acceptance:` declaration (natural-language dispatches paste the whole
/// task text as the tag), name a task file on disk (seat fire / relay queue
/// pass full paths), or be a bare task-file name under `~/.fleetd/tasks/`
/// (then the legacy hermes scratch dir). Anything unreadable defaults to
/// adversarial — the safe gate.
fn task_spec_for_tag(tag: &str) -> fleetd_core::gate::TaskSpec {
    use fleetd_core::gate::{parse_acceptance, TaskSpec};
    if let Some(a) = parse_acceptance(tag) {
        return TaskSpec {
            acceptance: a,
            ..Default::default()
        };
    }
    if let Some(text) = task_text_for_tag(tag) {
        return TaskSpec::from_task_text(&text);
    }
    TaskSpec::default()
}

/// Resolve the full job payload trio for a dispatch tag (JOB-PAYLOAD):
/// parse the task text's declaration block; the seat name doubles as the
/// repo hint (seat == workspace == repo in the fleet convention).
/// Ok(None) = the book declares no trio (legacy shape — nothing to store).
/// Err = the book declares a broken trio — the dispatch() pre-gate refuses
/// these before launch; the recorder keeps the error for the ledger.
fn payload_for_tag(tag: &str, seat: &str) -> Result<Option<fleetd_core::job::JobPayload>, String> {
    let Some(text) = task_text_for_tag(tag) else {
        return Ok(None);
    };
    if fleetd_core::job::declared_keys(&text).is_empty() {
        return Ok(None);
    }
    fleetd_core::job::JobPayload::from_task_text(&text, Some(seat)).map(Some)
}

/// Register a dispatch so later events can be classified. The acceptance
/// tier is resolved from the task text up front so review faces can show
/// what mode of check the dispatch owes.
pub fn record_dispatch(
    c: &Connection,
    seat: &str,
    tag: &str,
    baseline: Option<&str>,
) -> Result<i64> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Baseline capture (FLEETD-GATE-001): verdicts classify the seat's HEAD
    // against this baseline — without one every stop event reads untracked
    // and the gate never sees a completion. Callers rarely know the head, so
    // capture it from the seat workspace (the fleet-wide seat=workspace-dir
    // convention). Best effort: remote seats without a local checkout stay
    // None (untracked, the pre-gate behavior).
    let captured = baseline
        .map(|b| b.to_string())
        .or_else(|| capture_seat_head(c, seat));
    // Payload trio (JOB-PAYLOAD): declared books store their env/data
    // halves as JSON for observability; legacy books store NULL. A broken
    // trio stores the refusal text in env_spec — the ledger keeps the why.
    let (env_spec, data_spec) = match payload_for_tag(tag, seat) {
        Ok(Some(p)) => p.spec_json(),
        Ok(None) => (None, None),
        Err(why) => (Some(format!("invalid: {why}")), None),
    };
    c.execute(
        "INSERT INTO dispatches(seat,tag,fired_at,baseline_head,acceptance,env_spec,data_spec)
         VALUES(?1,?2,?3,?4,?5,?6,?7)",
        rusqlite::params![
            seat,
            tag,
            ts,
            captured,
            task_spec_for_tag(tag).acceptance.as_str(),
            env_spec,
            data_spec
        ],
    )?;
    Ok(c.last_insert_rowid())
}

/// Current short HEAD of a seat's workspace repo; None when the dir is
/// missing or not a repository. The seat's registered cwd (SEAT-CHANNEL-STREAM
/// bootstrap records it for both tmux and stream seats) wins over the
/// fleet-wide seat=workspace-dir convention, which stays as the fallback for
/// rows registered before the cwd column existed.
fn capture_seat_head(c: &Connection, seat: &str) -> Option<String> {
    let cwd: Option<String> = c
        .query_row(
            "SELECT cwd FROM seats WHERE seat=?1",
            rusqlite::params![seat],
            |r| r.get(0),
        )
        .unwrap_or(None);
    let mut dirs: Vec<String> = Vec::new();
    if let Some(d) = cwd.filter(|d| !d.is_empty()) {
        dirs.push(d);
    }
    dirs.push(format!("/home/cui/workspaces/{seat}"));
    dirs.iter().map(|d| git_head(d)).find(|h| h.is_some()).flatten()
}

/// Short HEAD of one directory's repo; None when missing or not a repository.
fn git_head(dir: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["-C", dir, "rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !head.is_empty()).then_some(head)
}

/// Per-seat aggregate counts for `fleetd status` over the last `days`.
/// `completed` counts only gate-passed completions (state='done' with the
/// completed outcome); `review`/`review_failed` surface the gate backlog so
/// the panel shows work waiting on a checker, not silently "done".
pub struct SeatProgress {
    pub seat: String,
    pub fired: i64,
    pub completed: i64,
    pub inflight: i64,
    pub stalled: i64,
    pub partial: i64,
    pub review: i64,
    pub review_failed: i64,
}

pub fn progress(c: &Connection, days: u64) -> Result<Vec<SeatProgress>> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .saturating_sub(days * 86400);
    let mut st = c.prepare(
        "SELECT seat,
            COUNT(*) AS fired,
            COALESCE(SUM(outcome='completed' AND state='done'), 0) AS completed,
            COALESCE(SUM(outcome IS NULL), 0) AS inflight,
            COALESCE(SUM(outcome='stalled'), 0) AS stalled,
            COALESCE(SUM(outcome='partial'), 0) AS partial,
            COALESCE(SUM(state='review'), 0) AS review,
            COALESCE(SUM(state='review_failed'), 0) AS review_failed
         FROM dispatches WHERE fired_at > ?1
         GROUP BY seat ORDER BY seat",
    )?;
    let rows = st
        .query_map(rusqlite::params![since as i64], |r| {
            Ok(SeatProgress {
                seat: r.get(0)?,
                fired: r.get(1)?,
                completed: r.get(2)?,
                inflight: r.get(3)?,
                stalled: r.get(4)?,
                partial: r.get(5)?,
                review: r.get(6)?,
                review_failed: r.get(7)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

// --- adversarial review gate face (FLEETD-GATE-001, 2026-11-28) ---

/// One dispatch awaiting (or bounced from) adversarial review.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReviewRow {
    pub id: i64,
    pub seat: String,
    pub tag: String,
    /// 'review' (awaiting a checker) or 'review_failed' (bounced, re-opened,
    /// awaiting the seat's next verdict).
    pub state: String,
    pub acceptance: Option<String>,
    pub baseline_head: Option<String>,
    pub head_at_finish: Option<String>,
    pub fired_at: i64,
    pub finished_at: Option<i64>,
    pub reject_count: i64,
    pub review_note: Option<String>,
    pub evidence_path: Option<String>,
}

fn review_row(r: &rusqlite::Row) -> rusqlite::Result<ReviewRow> {
    Ok(ReviewRow {
        id: r.get(0)?,
        seat: r.get(1)?,
        tag: r.get(2)?,
        state: r.get(3)?,
        acceptance: r.get(4)?,
        baseline_head: r.get(5)?,
        head_at_finish: r.get(6)?,
        fired_at: r.get(7)?,
        finished_at: r.get(8)?,
        reject_count: r.get(9)?,
        review_note: r.get(10)?,
        evidence_path: r.get(11)?,
    })
}

const REVIEW_COLS: &str =
    "id,seat,tag,state,acceptance,baseline_head,head_at_finish,fired_at,finished_at,\
     reject_count,review_note,evidence_path";

/// The review backlog: every dispatch in `review` or `review_failed`, newest
/// fire first. This is the checker's work queue — entries leave only through
/// review_pass / review_fail.
pub fn review_list(c: &Connection) -> Result<Vec<ReviewRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {REVIEW_COLS} FROM dispatches
         WHERE state IN ('review','review_failed')
         ORDER BY fired_at DESC"
    ))?;
    let rows = st
        .query_map([], review_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn dispatch_state(c: &Connection, id: i64) -> Result<Option<String>> {
    let mut st = c.prepare("SELECT state FROM dispatches WHERE id = ?1")?;
    Ok(st
        .query_row(rusqlite::params![id], |r| r.get(0))
        .optional()?)
}

// --- dashboard read faces (FLEETD-DASHBOARD-001) ---
// Read-only list queries backing the web board's dispatches block and event
// tail. JSON-only GET exposure; never a write path.

/// One dispatch in the board list (any state).
#[derive(Debug, Clone, serde::Serialize)]
pub struct DispatchRow {
    pub id: i64,
    pub seat: String,
    pub tag: String,
    /// fired / inflight / partial / done / review / review_failed / stalled…
    pub state: String,
    pub fired_at: i64,
    pub finished_at: Option<i64>,
    pub baseline_head: Option<String>,
    pub head_at_finish: Option<String>,
    pub reject_count: i64,
    pub evidence_path: Option<String>,
}

/// Recent dispatches, newest fire first, capped at `limit` — the board's
/// dispatches block (in-flight/review highlighting is the page's concern).
pub fn dispatch_list(c: &Connection, limit: u32) -> Result<Vec<DispatchRow>> {
    let mut st = c.prepare(
        "SELECT id,seat,tag,state,fired_at,finished_at,baseline_head,head_at_finish,\
         reject_count,evidence_path
         FROM dispatches ORDER BY fired_at DESC, id DESC LIMIT ?1",
    )?;
    let rows = st
        .query_map(rusqlite::params![limit], |r| {
            Ok(DispatchRow {
                id: r.get(0)?,
                seat: r.get(1)?,
                tag: r.get(2)?,
                state: r.get(3)?,
                fired_at: r.get(4)?,
                finished_at: r.get(5)?,
                baseline_head: r.get(6)?,
                head_at_finish: r.get(7)?,
                reject_count: r.get(8)?,
                evidence_path: r.get(9)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// One ledger event in the board's tail.
#[derive(Debug, Clone, serde::Serialize)]
pub struct EventRow {
    pub id: i64,
    pub ts: i64,
    pub seat: String,
    pub kind: String,
    pub verdict: Option<String>,
    pub head: Option<String>,
    pub open_count: Option<i64>,
    pub dirty_count: Option<i64>,
}

/// Recent events, newest first, capped at `limit` — the board's event tail.
pub fn events_list(c: &Connection, limit: u32) -> Result<Vec<EventRow>> {
    let mut st = c.prepare(
        "SELECT id,ts,seat,kind,verdict,head,open_count,dirty_count
         FROM events ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = st
        .query_map(rusqlite::params![limit], |r| {
            Ok(EventRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                seat: r.get(2)?,
                kind: r.get(3)?,
                verdict: r.get(4)?,
                head: r.get(5)?,
                open_count: r.get(6)?,
                dirty_count: r.get(7)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Pass a review: the dispatch lands as done and the evidence path is
/// recorded for audit. Evidence is mandatory — "no evidence, no done" is
/// the whole hook this gate exists to enforce.
pub fn review_pass(c: &Connection, id: i64, evidence: &str) -> Result<()> {
    let state = dispatch_state(c, id)?.context(format!("no such dispatch {id}"))?;
    anyhow::ensure!(
        state == "review",
        "dispatch {id} is not awaiting review (state={state})"
    );
    anyhow::ensure!(
        !evidence.trim().is_empty(),
        "evidence required: review pass without evidence is refused"
    );
    // GATE-EVIDENCE-001: a non-empty string is not evidence — the
    // reference must resolve (local file/dir) or be an explicit
    // cross-machine/URL reference before a dispatch lands done.
    crate::queue::validate_evidence_reference(evidence)?;
    // GATE-STATE-RACE-001: the UPDATE re-checks the state the verdict was
    // made on — a concurrent pass/reject (or a reopen) between the check
    // and this write must surface as a conflict, not overwrite it.
    let n = c.execute(
        "UPDATE dispatches SET state='done', evidence_path=?2 WHERE id=?1 AND state='review'",
        rusqlite::params![id, evidence.trim()],
    )?;
    if n == 0 {
        anyhow::bail!(
            "state conflict: dispatch {id} left review before the verdict landed; the stale pass is refused"
        );
    }
    // GATE-QUEUE-E2E-001: a queue-dispatched job's gate pass IS the job's
    // done — the queue row closes with the same evidence, the note keeps
    // the dispatch id traceable. Best effort: the dispatch verdict stands
    // even if the mirror hits a snag (it is reported, never swallowed).
    if let Ok(tag) = dispatch_tag(c, id) {
        if let Some(job) = crate::queue::id_from_gate_tag(&tag) {
            if let Err(e) = crate::queue::gate_pass(c, &job, id, evidence.trim()) {
                eprintln!("queue gate-sync: job {job} not closed ({e:#})");
            }
        }
    }
    Ok(())
}

/// The dispatch row's tag (the task file path a queue dispatch rode in on).
fn dispatch_tag(c: &Connection, id: i64) -> Result<String> {
    c.query_row(
        "SELECT tag FROM dispatches WHERE id=?1",
        [id],
        |r| r.get(0),
    )
    .context(format!("no such dispatch {id}"))
}

/// Fail a review: bounce the dispatch back to the seat — state becomes
/// review_failed and the row re-opens (finished_at cleared) so the seat's
/// next Stop-hook verdict re-classifies against it. The reason goes on the
/// row (review_note) and into the event chain (review_rejected). Returns
/// true when this bounce crossed the escalation threshold (>= 2 rejections
/// escalates to the orchestrator).
pub fn review_fail(c: &Connection, id: i64, reason: &str) -> Result<bool> {
    let state = dispatch_state(c, id)?.context(format!("no such dispatch {id}"))?;
    anyhow::ensure!(
        state == "review",
        "dispatch {id} is not awaiting review (state={state})"
    );
    anyhow::ensure!(
        !reason.trim().is_empty(),
        "reason required: a rejection must say what failed"
    );
    // GATE-STATE-RACE-001: the CAS write comes first — a row that left
    // review between the check and this write (concurrent verdict, reopen)
    // must surface as a conflict BEFORE any side effects. Seat read and
    // event recording happen only after the UPDATE is confirmed applied;
    // reject_count has already been incremented, so `rejects` is the new
    // total from here on.
    let n = c.execute(
        "UPDATE dispatches SET state='review_failed', review_note=?2,
         reject_count=reject_count+1, finished_at=NULL, outcome=NULL WHERE id=?1 AND state='review'",
        rusqlite::params![id, reason.trim()],
    )?;
    if n == 0 {
        anyhow::bail!(
            "state conflict: dispatch {id} left review before the verdict landed; the stale rejection is refused"
        );
    }
    let (seat, rejects): (String, i64) = c.query_row(
        "SELECT seat, reject_count FROM dispatches WHERE id = ?1",
        rusqlite::params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    record_event(
        c,
        &seat,
        "review_rejected",
        None,
        Some(&format!("dispatch {id} bounced: {}", reason.trim())),
    )?;
    let escalated = rejects >= 2;
    if escalated {
        record_event(
            c,
            &seat,
            "review_escalated",
            None,
            Some(&format!(
                "dispatch {id} rejected {rejects} times; orchestrator must intervene"
            )),
        )?;
    }
    // GATE-QUEUE-E2E-001: the bounce shows on the queue row too — status
    // stays claimed/delivered (the seat keeps the work; the reopened
    // dispatch re-classifies on the seat's next stop), the note says why.
    if let Ok(tag) = dispatch_tag(c, id) {
        if let Some(job) = crate::queue::id_from_gate_tag(&tag) {
            let _ = c.execute(
                "UPDATE task_queue SET note=?2 WHERE id=?1
                 AND status IN ('claimed','delivered')",
                rusqlite::params![
                    job,
                    format!("gate bounce (dispatch {id}, reject {rejects}): {}", reason.trim())
                ],
            );
        }
    }
    Ok(escalated)
}

/// Per-seat count of dispatches awaiting review — the board field every
/// dashboard reads from /v1/fleet to see the gate backlog at a glance.
pub fn review_counts_by_seat(c: &Connection) -> Result<Vec<(String, i64)>> {
    let mut st = c.prepare(
        "SELECT seat, COUNT(*) FROM dispatches
         WHERE state='review' GROUP BY seat ORDER BY seat",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Review-stale watchdog: reviews older than 24h get exactly one
/// review_stale event each (deduped by the dispatch reference in the note).
/// Deliberately NO auto-pass — a stale review keeps waiting; only the
/// orchestrator decides (a backlog is acceptable, a false pass is not).
pub fn review_stale_alerts(c: &Connection) -> Result<Vec<i64>> {
    const REVIEW_STALE_SECS: i64 = 24 * 3600;
    let cutoff = now_secs() - REVIEW_STALE_SECS;
    let mut st = c.prepare(
        "SELECT id, seat FROM dispatches
         WHERE state='review' AND finished_at IS NOT NULL AND finished_at < ?1
         ORDER BY id",
    )?;
    let stale: Vec<(i64, String)> = st
        .query_map(rusqlite::params![cutoff], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut alerted = Vec::new();
    for (id, seat) in stale {
        let pattern = format!("dispatch={id} %");
        let seen: bool = c
            .query_row(
                "SELECT 1 FROM events WHERE kind='review_stale' AND note LIKE ?1 LIMIT 1",
                rusqlite::params![pattern],
                |_r| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !seen {
            record_event(
                c,
                &seat,
                "review_stale",
                None,
                Some(&format!(
                    "dispatch={id} in review >24h; orchestrator check overdue"
                )),
            )?;
            alerted.push(id);
        }
    }
    Ok(alerted)
}

/// Append a control-plane event. Gate notifications ride the same events
/// chain the Stop hooks write, so every existing reader sees them.
pub fn record_event(
    c: &Connection,
    seat: &str,
    kind: &str,
    head: Option<&str>,
    note: Option<&str>,
) -> Result<()> {
    let ts = now_secs();
    c.execute(
        "INSERT INTO events(ts,seat,head,kind,note) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![ts, seat, head, kind, note],
    )?;
    // L4: a fresh infra_down row fans out to ntfy, best effort (notify.rs).
    if kind == "infra_down" {
        crate::notify::push_down(seat, ts);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advanced_clean_is_completed() {
        assert_eq!(
            classify(Some("aaa"), Some("bbb"), Some(0)),
            Verdict::Completed
        );
    }
    #[test]
    fn advanced_dirty_is_partial() {
        assert_eq!(
            classify(Some("aaa"), Some("bbb"), Some(3)),
            Verdict::Partial
        );
    }
    #[test]
    fn unchanged_dirty_is_stalled() {
        assert_eq!(
            classify(Some("aaa"), Some("aaa"), Some(2)),
            Verdict::Stalled
        );
    }
    #[test]
    fn unchanged_clean_is_no_progress() {
        assert_eq!(
            classify(Some("aaa"), Some("aaa"), Some(0)),
            Verdict::NoProgress
        );
    }
    #[test]
    fn no_baseline_is_untracked() {
        assert_eq!(classify(None, Some("bbb"), Some(0)), Verdict::Untracked);
        assert_eq!(classify(Some("aaa"), None, Some(0)), Verdict::Untracked);
    }
    #[test]
    fn case_sensitive_head_compare() {
        // Git short heads are lowercase hex; "AAA" must not equal "aaa".
        assert_eq!(
            classify(Some("aaa"), Some("AAA"), Some(0)),
            Verdict::Completed
        );
    }

    #[test]
    fn stream_bootstrap_upsert_flips_executor_on_an_existing_seat() {
        let c = mem();
        // The migration shape: a seat first seen on tmux, cwd never
        // registered, mid-turn. Bootstrap --stream must flip the executor
        // and refresh cwd without touching operational status.
        c.execute(
            "INSERT INTO seats (seat, cwd, status, executor, updated_at)
             VALUES ('mig-seat', '', 'busy', 'tmux', 1)",
            [],
        )
        .unwrap();
        upsert_seat_executor(&c, "mig-seat", "/tmp/mig", "stream").unwrap();
        let (ex, cwd, status): (String, String, String) = c
            .query_row(
                "SELECT executor, cwd, status FROM seats WHERE seat = 'mig-seat'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(ex, "stream");
        assert_eq!(cwd, "/tmp/mig");
        assert_eq!(status, "busy", "bootstrap must not reset a live status");

        // A seat with no row yet is created idle.
        upsert_seat_executor(&c, "mig-new", "/tmp/new", "stream").unwrap();
        let (ex, status): (String, String) = c
            .query_row(
                "SELECT executor, status FROM seats WHERE seat = 'mig-new'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(ex, "stream");
        assert_eq!(status, "idle");

        // The closed executor enum stays closed.
        assert!(upsert_seat_executor(&c, "mig-bad", "/tmp", "docker").is_err());
    }

    #[test]
    fn capture_seat_head_prefers_the_registered_cwd_then_the_convention() {
        let c = mem();
        // The test binary runs inside this repo checkout — an honest HEAD.
        let repo = std::env::current_dir().unwrap();
        c.execute(
            "INSERT INTO seats (seat, cwd, status, updated_at) VALUES ('cap-seat', ?1, 'idle', 0)",
            rusqlite::params![repo.display().to_string()],
        )
        .unwrap();
        let head = capture_seat_head(&c, "cap-seat");
        assert!(head.is_some(), "registered cwd is a git repo: {repo:?}");

        // A cwd that is not a repo (and no convention dir either — the seat
        // name is unique per process) reads None, never a wrong-repo head.
        let miss = format!("cap-miss-{}", std::process::id());
        c.execute(
            "INSERT INTO seats (seat, cwd, status, updated_at) VALUES (?1, '/tmp/no-such-dir-capture', 'idle', 0)",
            rusqlite::params![miss],
        )
        .unwrap();
        assert_eq!(capture_seat_head(&c, &miss), None);

        // An empty cwd is skipped (legacy rows), same None contract.
        let empty = format!("cap-empty-{}", std::process::id());
        c.execute(
            "INSERT INTO seats (seat, cwd, status, updated_at) VALUES (?1, '', 'idle', 0)",
            rusqlite::params![empty],
        )
        .unwrap();
        assert_eq!(capture_seat_head(&c, &empty), None);
    }

    fn mem() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE dispatches (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                seat TEXT NOT NULL, tag TEXT NOT NULL, fired_at INTEGER NOT NULL,
                baseline_head TEXT, finished_at INTEGER, outcome TEXT,
                head_at_finish TEXT, open_at_finish INTEGER, dirty_at_finish INTEGER, note TEXT,
                state TEXT NOT NULL DEFAULT 'active', acceptance TEXT,
                evidence_path TEXT, review_note TEXT,
                reject_count INTEGER NOT NULL DEFAULT 0,
                env_spec TEXT, data_spec TEXT);
             CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL, seat TEXT NOT NULL, head TEXT,
                open_count INTEGER, dirty_count INTEGER, kind TEXT, verdict TEXT,
                note TEXT);
             CREATE TABLE presence (
                seat TEXT PRIMARY KEY, state TEXT NOT NULL, transcript_path TEXT,
                last_event_ts INTEGER, last_output_ts INTEGER, pending_tool_use INTEGER,
                open_todos INTEGER, blocked_todos INTEGER, updated_at INTEGER NOT NULL);
             CREATE TABLE memory (
                id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL,
                seat TEXT, tag TEXT, content TEXT NOT NULL, source TEXT,
                created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                UNIQUE(key));
             CREATE TABLE seats (
                seat TEXT PRIMARY KEY, cwd TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'idle', current_tag TEXT,
                baseline_head TEXT, updated_at INTEGER NOT NULL,
                stopped_by TEXT, stopped_at INTEGER,
                executor TEXT NOT NULL DEFAULT 'tmux');",
        )
        .unwrap();
        c
    }

    #[test]
    fn stop_closes_the_newest_row_when_two_inflight_share_one_second() {
        // GATE-001-INFLIGHT: a review_failed reopen and a fresh dispatch can
        // both be open with the same fired_at second. The tiebreak must be
        // id DESC — a stop event then closes the NEWEST row and leaves the
        // older one open, never the reverse.
        let c = mem();
        for (tag, fired) in [("reopened-old", 1000), ("fresh-new", 1000)] {
            c.execute(
                "INSERT INTO dispatches(seat,tag,fired_at,baseline_head,state) VALUES('kode',?1,?2,'aaa','active')",
                rusqlite::params![tag, fired],
            )
            .unwrap();
        }
        let (picked, tag, _) = inflight(&c, "kode").unwrap().expect("two rows in flight");
        assert_eq!(tag, "fresh-new", "inflight() must pick the newest id on a tie");
        let v = ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(v, Verdict::Completed);
        let (closed_tag, open_tag): (Option<String>, Option<String>) = c
            .query_row(
                "SELECT
                    (SELECT tag FROM dispatches WHERE id=?1),
                    (SELECT tag FROM dispatches WHERE finished_at IS NULL)",
                rusqlite::params![picked],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(closed_tag.as_deref(), Some("fresh-new"), "stop closed the newest row");
        assert_eq!(open_tag.as_deref(), Some("reopened-old"), "the older row stays open");
    }

    #[test]
    fn ingest_completes_inflight() {
        let c = mem();
        record_dispatch(&c, "kode", "kode-x-001", Some("aaa")).unwrap();
        let v = ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(9),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(v, Verdict::Completed);
        let (outcome, state): (String, String) = c
            .query_row(
                "SELECT outcome, state FROM dispatches WHERE seat='kode'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(outcome, "completed");
        // The gate (FLEETD-GATE-001): a bare task defaults to adversarial,
        // so the completed dispatch waits in review, not done.
        assert_eq!(state, "review");
    }

    #[test]
    fn a_stamped_stop_closes_its_own_attempt_row() {
        let c = mem();
        let old = record_dispatch(&c, "kode", "old-tag", Some("aaa")).unwrap();
        let new = record_dispatch(&c, "kode", "new-tag", Some("aaa")).unwrap();
        let v = ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: Some(old),
            },
        )
        .unwrap();
        assert_eq!(v, Verdict::Completed);
        let (old_done, new_done): (Option<i64>, Option<i64>) = c
            .query_row(
                "SELECT
                    (SELECT finished_at FROM dispatches WHERE id=?1),
                    (SELECT finished_at FROM dispatches WHERE id=?2)",
                rusqlite::params![old, new],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(old_done.is_some(), "the stamped attempt closed");
        assert!(new_done.is_none(), "the other in-flight row stays open");
    }

    #[test]
    fn a_late_stop_for_a_closed_attempt_closes_nothing() {
        let c = mem();
        let old = record_dispatch(&c, "kode", "old-tag", Some("aaa")).unwrap();
        let new = record_dispatch(&c, "kode", "new-tag", Some("aaa")).unwrap();
        // Close the old attempt the normal way; then its stop replays late.
        let late = SeatEvent {
            seat: "kode".into(),
            head: Some("bbb".into()),
            open: Some(0),
            blocked: Some(0),
            dirty: Some(0),
            kind: "stop".into(),
            attempt: Some(old),
        };
        ingest(&c, &late).unwrap();
        let v = ingest(&c, &late).unwrap();
        assert_eq!(
            v,
            Verdict::Untracked,
            "the attempt is gone: nothing to judge against"
        );
        let new_done: Option<i64> = c
            .query_row(
                "SELECT finished_at FROM dispatches WHERE id=?1",
                [new],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            new_done.is_none(),
            "the late stop must not close the other row"
        );
    }

    #[test]
    fn a_replayed_stop_closes_exactly_once() {
        let c = mem();
        let id = record_dispatch(&c, "kode", "t1", Some("aaa")).unwrap();
        let ev = SeatEvent {
            seat: "kode".into(),
            head: Some("bbb".into()),
            open: Some(0),
            blocked: Some(0),
            dirty: Some(0),
            kind: "stop".into(),
            attempt: Some(id),
        };
        ingest(&c, &ev).unwrap();
        ingest(&c, &ev).unwrap();
        let (finished, reviews): (Option<i64>, i64) = c
            .query_row(
                "SELECT
                    (SELECT finished_at FROM dispatches WHERE id=?1),
                    (SELECT COUNT(*) FROM events WHERE kind='review_pending')",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(finished.is_some(), "the attempt closed");
        assert_eq!(reviews, 1, "the gate ran once, not once per replay");
    }

    #[test]
    fn a_gate_pass_closes_the_queue_job_with_the_evidence() {
        let c = mem();
        // A queue-dispatched job: row delivered, dispatch tag = the queue
        // brief path (structural: any .fleetd/queue dir resolves).
        let tag = "/tmp/rig-home/.fleetd/queue/q7.md".to_string();
        c.execute_batch(crate::queue::ddl()).unwrap();
        c.execute_batch(crate::seatqueue::ddl()).unwrap();
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, priority, preemptible,
                status, claimed_by, claimed_at, attempt, created_at, source, requires)
             VALUES ('q7', 'fleetd', 'orig.md', 5, 1, 'delivered', 'kode', 1, 1, 1, 'user', '[]')",
            [],
        )
        .unwrap();
        let id = record_dispatch(&c, "kode", &tag, Some("aaa")).unwrap();
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: Some(id),
            },
        )
        .unwrap();
        let ev = std::env::temp_dir().join("gate-sync-evidence.txt");
        std::fs::write(&ev, b"verify log").unwrap();
        let evidence = ev.display().to_string();
        review_pass(&c, id, &evidence).unwrap();
        let (status, ev_path, note): (String, String, String) = c
            .query_row(
                "SELECT status, evidence_path, note FROM task_queue WHERE id='q7'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "done", "the gate pass is the job's done");
        assert_eq!(ev_path, evidence, "the same evidence rides");
        assert!(note.contains(&format!("dispatch {id}")), "{note}");
        let _ = std::fs::remove_file(&ev);
    }

    #[test]
    fn a_gate_bounce_marks_the_note_but_keeps_the_work() {
        let c = mem();
        let tag = "/tmp/rig-home/.fleetd/queue/q8.md".to_string();
        c.execute_batch(crate::queue::ddl()).unwrap();
        c.execute_batch(crate::seatqueue::ddl()).unwrap();
        c.execute(
            "INSERT INTO task_queue (id, repo, task_file, priority, preemptible,
                status, claimed_by, claimed_at, attempt, created_at, source, requires)
             VALUES ('q8', 'fleetd', 'orig.md', 5, 1, 'delivered', 'kode', 1, 1, 1, 'user', '[]')",
            [],
        )
        .unwrap();
        let id = record_dispatch(&c, "kode", &tag, Some("aaa")).unwrap();
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: Some(id),
            },
        )
        .unwrap();
        review_fail(&c, id, "verify: red").unwrap();
        let (status, note): (String, Option<String>) = c
            .query_row(
                "SELECT status, note FROM task_queue WHERE id='q8'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "delivered", "the seat keeps the work");
        let note = note.unwrap_or_default();
        assert!(note.contains("gate bounce"), "the bounce is visible: {note}");
    }

    #[test]
    fn a_gate_pass_without_a_queue_tag_touches_no_queue_row() {
        let c = mem();
        c.execute_batch(crate::queue::ddl()).unwrap();
        let id = record_dispatch(&c, "kode", "plain-tag", Some("aaa")).unwrap();
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: Some(id),
            },
        )
        .unwrap();
        let ev = std::env::temp_dir().join("gate-sync-evidence2.txt");
        std::fs::write(&ev, b"log").unwrap();
        // No task_queue rows exist; the pass must go through untouched.
        review_pass(&c, id, &ev.display().to_string()).unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM task_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        let _ = std::fs::remove_file(&ev);
    }

    #[test]
    fn ingest_without_dispatch_is_untracked_but_recorded() {
        let c = mem();
        let v = ingest(
            &c,
            &SeatEvent {
                seat: "falcon".into(),
                head: Some("bbb".into()),
                open: Some(1),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(v, Verdict::Untracked);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM events WHERE seat='falcon'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn observational_event_does_not_close_dispatch() {
        let c = mem();
        record_dispatch(&c, "kode", "t1", Some("aaa")).unwrap();
        // notification kind must be recorded but leave dispatch in-flight
        let v = ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(1),
                blocked: Some(0),
                dirty: Some(0),
                kind: "observational".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(v, Verdict::Untracked);
        let (finished, outcome): (Option<i64>, Option<String>) = c
            .query_row(
                "SELECT finished_at, outcome FROM dispatches WHERE seat='kode'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            finished.is_none(),
            "observational event must NOT close dispatch"
        );
        assert!(outcome.is_none());
        // terminal stop now closes it correctly
        let v2 = ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(1),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(v2, Verdict::Completed);
        let outcome2: String = c
            .query_row(
                "SELECT outcome FROM dispatches WHERE seat='kode'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome2, "completed");
    }

    #[test]
    fn pane_died_event_is_observational() {
        // The tmux death hook's kind records the death without closing the
        // in-flight dispatch: death vs completion stays with the reconcile
        // layer (FLEETD-TMUXHOOK-001).
        let c = mem();
        record_dispatch(&c, "kode", "t1", Some("aaa")).unwrap();
        let v = ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "pane_died".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(v, Verdict::Untracked);
        let (finished, outcome): (Option<i64>, Option<String>) = c
            .query_row(
                "SELECT finished_at, outcome FROM dispatches WHERE seat='kode'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(finished.is_none(), "pane_died must NOT close the dispatch");
        assert!(outcome.is_none());
        let kind: String = c
            .query_row("SELECT kind FROM events WHERE seat='kode'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kind, "pane_died");
    }

    #[test]
    fn progress_counts_by_outcome() {
        let c = mem();
        // t1 self-check: its completion passes the gate and counts as done.
        record_dispatch(&c, "kode", "t1\nacceptance: self-check", Some("aaa")).unwrap();
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        record_dispatch(&c, "kode", "t2", Some("bbb")).unwrap();
        // t2: baseline bbb, head bbb (unchanged), dirty>0 → stalled
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(4),
                blocked: Some(0),
                dirty: Some(2),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        let rows = progress(&c, 1).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].fired, 2);
        assert_eq!(rows[0].completed, 1);
        assert_eq!(rows[0].stalled, 1);
    }

    #[test]
    fn presence_upsert_and_filter_roundtrip() {
        let c = mem();
        presence_upsert(
            &c,
            "kode",
            "active",
            Some("/t/kode.jsonl"),
            Some(111),
            Some(112),
            false,
            3,
            1,
            200,
        )
        .unwrap();
        presence_upsert(&c, "courier", "idle", None, None, None, true, 0, 0, 201).unwrap();
        // Upsert overwrites in place (no duplicate rows).
        presence_upsert(
            &c,
            "kode",
            "stuck",
            Some("/t/kode.jsonl"),
            Some(150),
            Some(150),
            true,
            3,
            1,
            300,
        )
        .unwrap();
        let all = presence_rows(&c, "").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seat, "courier"); // seat order
        let kode = all.iter().find(|r| r.seat == "kode").unwrap();
        assert_eq!(kode.state, "stuck");
        assert_eq!(kode.open, 3);
        assert_eq!(kode.blocked, 1);
        assert_eq!(kode.last_event_ts, Some(150));
        // State filter narrows to matching rows only.
        let idle = presence_rows(&c, "idle").unwrap();
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].seat, "courier");
        assert_eq!(idle[0].last_commit, None);
        assert_eq!(presence_rows(&c, "gone").unwrap().len(), 0);
    }

    fn put_blocker(c: &Connection, seat: &str, key: &str, content: &str) {
        memory_put(c, key, Some(seat), Some("blocker"), content, Some("fleetd")).unwrap();
    }

    #[test]
    fn dashboard_lists_newest_first_and_capped() {
        let c = mem();
        for (seat, tag, state, fired) in [
            ("a", "old", "done", 1000),
            ("b", "newest", "review", 3000),
            ("c", "mid", "active", 2000),
        ] {
            c.execute(
                "INSERT INTO dispatches(seat,tag,fired_at,state) VALUES(?1,?2,?3,?4)",
                rusqlite::params![seat, tag, fired, state],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO events(ts,seat,kind,verdict) VALUES(100,'a','stop','clean')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO events(ts,seat,kind) VALUES(200,'b','pane_died')",
            [],
        )
        .unwrap();
        let d = dispatch_list(&c, 2).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].tag, "newest", "newest fire first");
        assert_eq!(d[0].state, "review");
        assert_eq!(d[1].tag, "mid");
        let e = events_list(&c, 1).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].seat, "b", "newest id first");
        assert_eq!(e[0].verdict, None);
    }

    #[test]
    fn memory_put_get_roundtrip() {
        let c = mem();
        put_blocker(&c, "kode", "seat:kode:blocked", "winpkg sign-tool missing");
        let row = memory_get(&c, "seat:kode:blocked").unwrap().unwrap();
        assert_eq!(row.seat.as_deref(), Some("kode"));
        assert_eq!(row.tag.as_deref(), Some("blocker"));
        assert_eq!(row.content, "winpkg sign-tool missing");
        assert_eq!(row.source.as_deref(), Some("fleetd"));
        assert_eq!(row.created_at, row.updated_at, "first write stamps both");
        assert!(memory_get(&c, "no-such-key").unwrap().is_none());
    }

    #[test]
    fn memory_put_upsert_overwrites_and_keeps_created_at() {
        let c = mem();
        put_blocker(&c, "kode", "k1", "old content");
        let first = memory_get(&c, "k1").unwrap().unwrap();
        // Sleep-free determinism: rewrite through the API, then compare.
        memory_put(
            &c,
            "k1",
            None,
            Some("decision"),
            "new content",
            Some("hermes"),
        )
        .unwrap();
        let second = memory_get(&c, "k1").unwrap().unwrap();
        assert_eq!(second.content, "new content");
        assert_eq!(second.seat, None, "upsert replaces seat too");
        assert_eq!(second.tag.as_deref(), Some("decision"));
        assert_eq!(second.source.as_deref(), Some("hermes"));
        assert_eq!(
            second.created_at, first.created_at,
            "created_at stays first-write"
        );
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM memory WHERE key='k1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1, "UNIQUE(key): upsert must not duplicate rows");
    }

    #[test]
    fn memory_list_filters_by_seat_and_tag() {
        let c = mem();
        put_blocker(&c, "apollo", "seat:apollo:blocked", "apollo stuck");
        put_blocker(&c, "atlas", "seat:atlas:blocked", "atlas stuck");
        memory_put(
            &c,
            "global:freeze",
            None,
            Some("decision"),
            "freeze week",
            None,
        )
        .unwrap();
        let apollo = memory_list(&c, Some("apollo"), None, 50).unwrap();
        assert_eq!(apollo.len(), 1);
        assert_eq!(apollo[0].key, "seat:apollo:blocked");
        let blockers = memory_list(&c, None, Some("blocker"), 50).unwrap();
        assert_eq!(blockers.len(), 2);
        let decisions = memory_list(&c, None, Some("decision"), 50).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].key, "global:freeze");
        // Seat filter excludes the global NULL-seat note.
        assert!(memory_list(&c, Some("apollo"), Some("decision"), 50)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn memory_list_orders_by_updated_desc_and_limits() {
        let c = mem();
        put_blocker(&c, "a", "k-a", "a");
        put_blocker(&c, "b", "k-b", "b");
        put_blocker(&c, "c", "k-c", "c");
        // Stamp distinct updated_at values: same-second writes would make
        // the DESC order ambiguous.
        for (key, ts) in [("k-a", 100), ("k-c", 90), ("k-b", 80)] {
            c.execute(
                "UPDATE memory SET updated_at=?1 WHERE key=?2",
                rusqlite::params![ts, key],
            )
            .unwrap();
        }
        let rows = memory_list(&c, None, None, 2).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].key, "k-a", "most recently updated first");
        assert_eq!(rows[1].key, "k-c");
    }

    #[test]
    fn memory_delete_reports_whether_row_existed() {
        let c = mem();
        put_blocker(&c, "kode", "k1", "x");
        assert!(memory_delete(&c, "k1").unwrap());
        assert!(!memory_delete(&c, "k1").unwrap(), "second delete = no row");
        assert!(memory_get(&c, "k1").unwrap().is_none());
    }

    #[test]
    fn memory_seat_counts_aggregate_per_seat() {
        let c = mem();
        put_blocker(&c, "apollo", "k1", "x");
        memory_put(&c, "k2", Some("apollo"), Some("decision"), "y", None).unwrap();
        put_blocker(&c, "atlas", "k3", "z");
        let counts = memory_seat_counts(&c).unwrap();
        assert_eq!(
            counts,
            vec![("apollo".to_string(), 2), ("atlas".to_string(), 1)]
        );
    }

    #[test]
    fn executor_defaults_to_tmux_for_unregistered_seats() {
        let c = mem();
        // No seats rows at all: every seat reads as tmux (workspace-scan default).
        assert_eq!(executor_of(&c, "apollo").unwrap(), "tmux");
        assert_eq!(executor_of(&c, "ghost").unwrap(), "tmux");
        // And the map is empty — absent rows stay tmux at the call site.
        assert!(executor_map(&c).unwrap().is_empty());
    }

    #[test]
    fn set_executor_roundtrip_creates_and_updates_rows() {
        let c = mem();
        set_executor(&c, "boxcar", "container").unwrap();
        assert_eq!(executor_of(&c, "boxcar").unwrap(), "container");
        // Re-registering with a different environment updates in place.
        set_executor(&c, "boxcar", "vm").unwrap();
        assert_eq!(executor_of(&c, "boxcar").unwrap(), "vm");
        // The map carries exactly the registered row.
        let map = executor_map(&c).unwrap();
        assert_eq!(map.get("boxcar").map(String::as_str), Some("vm"));
    }

    #[test]
    fn set_executor_rejects_unknown_environment_names() {
        let c = mem();
        assert!(set_executor(&c, "boxcar", "docker").is_err());
        assert!(set_executor(&c, "boxcar", "").is_err());
        // The rejection must not have written a row.
        assert_eq!(executor_of(&c, "boxcar").unwrap(), "tmux");
    }

    // --- job payload trio (FLEETD-JOB-PAYLOAD, 2026-11-30) ---

    #[test]
    fn dispatch_payload_columns_carry_declared_trio_and_null_for_legacy() {
        // a declared book: the tag IS inline text (any trio key flips the
        // inline path), columns carry the parsed halves as JSON
        let c = mem();
        let tag = "do the thing\nenv-repo: github:cuihairu/boundless@main\n\
                   data-input: /srv/seed.json\ndata-output: out/*.wasm\ncred: github-push\n";
        record_dispatch(&c, "boundless", tag, None).unwrap();
        let (env, data): (Option<String>, Option<String>) = c
            .query_row(
                "SELECT env_spec, data_spec FROM dispatches WHERE seat='boundless'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let env = env.expect("declared book stores env_spec");
        assert!(env.contains("\"branch\":\"main\""), "{env}");
        assert!(env.contains("\"runtime\":\"tmux\""), "{env}");
        let data = data.expect("declared book stores data_spec");
        assert!(data.contains("seed.json"), "{data}");
        assert!(data.contains("github-push"), "{data}");

        // a legacy book (no trio declarations): columns stay NULL, the row
        // still records — the compatibility shape
        let c2 = mem();
        record_dispatch(&c2, "servify", "fix the login null check", None).unwrap();
        let (env2, data2): (Option<String>, Option<String>) = c2
            .query_row(
                "SELECT env_spec, data_spec FROM dispatches WHERE seat='servify'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(
            env2.is_none() && data2.is_none(),
            "legacy book must store NULLs"
        );

        // a broken trio: the refusal lands in env_spec so the ledger keeps
        // the why (the dispatch() pre-gate refuses these before launch)
        let c3 = mem();
        record_dispatch(&c3, "x", "t\nenv-repo: not a repo shape at all\n", None).unwrap();
        let (env3, _): (Option<String>, Option<String>) = c3
            .query_row(
                "SELECT env_spec, data_spec FROM dispatches WHERE seat='x'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(env3
            .expect("refusal stored")
            .starts_with("invalid: illegal env-repo"));
    }

    #[test]
    fn verify_only_tag_is_inline_task_text_and_stays_adversarial() {
        // GATE-002: a natural-language brief that declares only `verify:`
        // is still the task text itself (not a file path); the gate reads
        // its checks off it and the acceptance stays the safe default.
        let c = mem();
        let tag = "fix the login\nverify: cargo test login\nscreenshot: docs/shot.png\n";
        assert!(tag_is_inline(tag));
        assert_eq!(task_text_for_tag(tag).as_deref(), Some(tag));
        record_dispatch(&c, "servify", tag, Some("aaa1111")).unwrap();
        let (acc, spec): (String, Option<String>) = c
            .query_row(
                "SELECT acceptance, env_spec FROM dispatches WHERE seat='servify'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(acc, "adversarial");
        assert!(spec.is_none(), "verify is a gate key, not a trio key");
        // A path that merely contains the word is a file tag, not text.
        assert!(!tag_is_inline("/home/cui/workspaces/kode/tasks/verify.md"));
    }

    #[test]
    fn migration_v17_deletes_machine_rows_keeps_real_seats() {
        // SEAT-HOST-SPLIT-001: a pre-v17 ledger with host registrations
        // (executor='machine') and real seats; migrate must delete only the
        // machine rows.
        let c = Connection::open_in_memory().unwrap();
        // v1 baseline already creates seats; migrate to v16 (the version
        // BEFORE the machine split — pinned, not max-1, so later migrations
        // never change which rows this test plants) and then plant the
        // legacy rows.
        let target = 16;
        run_migrations(
            &c,
            &MIGRATIONS
                .iter()
                .filter(|m| m.version <= target)
                .cloned()
                .collect::<Vec<_>>(),
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO seats (seat, cwd, status, executor, updated_at) VALUES
             ('imac', '/x', 'disabled', 'machine', 1),
             ('work-runner', '/x', 'disabled', 'machine', 1),
             ('local', '/x', 'idle', 'machine', 1),
             ('fleetd', '/w/fleetd', 'busy', 'tmux', 2),
             ('falcon', '/w/falcon', 'idle', 'tmux', 2);",
        )
        .unwrap();
        run_migrations(&c, MIGRATIONS).unwrap();
        let seats: Vec<String> = c
            .prepare("SELECT seat FROM seats ORDER BY seat")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            seats,
            vec!["falcon", "fleetd"],
            "machine rows gone: {seats:?}"
        );
        assert_eq!(schema_version(&c).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn migration_v9_adds_payload_columns() {
        // fresh db takes the full v1..v9 path; the payload columns must be
        // present at the head version (replay on a pre-v9 real ledger is
        // covered live by add_column_if_missing's presence guard)
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let cols: Vec<String> = c
            .prepare("PRAGMA table_info(dispatches)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            cols.iter().any(|c| c == "env_spec"),
            "env_spec added: {cols:?}"
        );
        assert!(
            cols.iter().any(|c| c == "data_spec"),
            "data_spec added: {cols:?}"
        );
        assert_eq!(schema_version(&c).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn migration_v13_marks_heartbeat_written_rows_unpinned() {
        // A v12-shaped table with a heartbeat-written row, then migrate:
        // the row survives, reads pinned = 0, and the ALTER path is safe to
        // replay over the pre-existing table.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(crate::iroh::endpoints_ddl()).unwrap();
        c.execute(
            "INSERT INTO iroh_endpoints (host, endpoint_id, added_at, last_seen_at)
             VALUES ('work-runner', 'abc', 1, 1)",
            [],
        )
        .unwrap();
        migrate(&c).unwrap();
        migrate(&c).unwrap();
        assert_eq!(schema_version(&c).unwrap(), SCHEMA_VERSION);
        let pinned: i64 = c
            .query_row(
                "SELECT pinned FROM iroh_endpoints WHERE host = 'work-runner'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pinned, 0);
        assert_eq!(crate::iroh::endpoint_get(&c, "work-runner").unwrap(), None);
    }

    #[test]
    fn migration_v10_adds_queue_requires_column() {
        // RES-CAPS-001: fresh db takes v1..v10; requires carries the JSON
        // array parsed from the task header at submit time.
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let cols: Vec<String> = c
            .prepare("PRAGMA table_info(task_queue)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            cols.iter().any(|c| c == "requires"),
            "requires added: {cols:?}"
        );
        assert_eq!(schema_version(&c).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn migration_v22_backfills_seat_machine_with_local_host() {
        // FLEET-FLEETVIEW-001: the migration adds seats.machine and
        // backfills it with the ledger-owning machine's host name — every
        // pre-existing row was written here, so the local host is the only
        // fact the migration can assert. Replays the migration body over a
        // legacy-shaped row to cover the presence guard + idempotent UPDATE.
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        c.execute(
            "INSERT INTO seats (seat, cwd, status, machine, updated_at)
             VALUES ('legacy', '/tmp', 'idle', NULL, 0)",
            [],
        )
        .unwrap();
        m22_seat_machine(&c).unwrap(); // replay on a migrated database
        let backfilled: Option<String> = c
            .query_row(
                "SELECT machine FROM seats WHERE seat = 'legacy'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap();
        assert_eq!(backfilled.as_deref(), Some(fleetd_core::topology::hostname().as_str()));
        // set_machine: stamps an existing row, no-ops on an unknown seat.
        c.execute(
            "INSERT INTO seats (seat, cwd, status, updated_at) VALUES ('map-seat', '/tmp', 'idle', 0)",
            [],
        )
        .unwrap();
        set_machine(&c, "map-seat", "work-runner").unwrap();
        set_machine(&c, "no-such-seat", "nowhere").unwrap(); // must not error nor create a row
        let machine: String = c
            .query_row("SELECT machine FROM seats WHERE seat = 'map-seat'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(machine, "work-runner");
        let rows: i64 = c
            .query_row("SELECT COUNT(*) FROM seats WHERE seat = 'no-such-seat'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "set_machine must not invent seats rows");
        assert_eq!(schema_version(&c).unwrap(), SCHEMA_VERSION);
    }

    // --- adversarial review gate (FLEETD-GATE-001, 2026-11-28) ---

    /// Drive one dispatch to the review state (adversarial default).
    fn dispatch_in_review(c: &Connection, seat: &str, tag: &str) -> i64 {
        record_dispatch(c, seat, tag, Some("aaa")).unwrap();
        ingest(
            c,
            &SeatEvent {
                seat: seat.into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        c.query_row(
            "SELECT id FROM dispatches WHERE seat=?1 ORDER BY id DESC LIMIT 1",
            rusqlite::params![seat],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn dispatch_col(c: &Connection, id: i64, col: &str) -> String {
        c.query_row(
            &format!("SELECT {col} FROM dispatches WHERE id=?1"),
            rusqlite::params![id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn event_count(c: &Connection, kind: &str) -> i64 {
        c.query_row(
            "SELECT COUNT(*) FROM events WHERE kind=?1",
            rusqlite::params![kind],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn completed_adversarial_enters_review_with_pending_event() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        assert_eq!(dispatch_col(&c, id, "state"), "review");
        assert_eq!(dispatch_col(&c, id, "outcome"), "completed");
        assert_eq!(dispatch_col(&c, id, "acceptance"), "adversarial");
        assert_eq!(event_count(&c, "review_pending"), 1);
    }

    #[test]
    fn completed_self_check_lands_done_without_review() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "t-docs\nacceptance: self-check");
        assert_eq!(dispatch_col(&c, id, "state"), "done");
        assert_eq!(dispatch_col(&c, id, "acceptance"), "self-check");
        assert_eq!(event_count(&c, "review_pending"), 0);
    }

    #[test]
    fn completed_user_verify_enters_review_and_flags_it() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "t-beacon\nacceptance: user-verify");
        assert_eq!(dispatch_col(&c, id, "state"), "review");
        assert_eq!(dispatch_col(&c, id, "acceptance"), "user-verify");
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind='review_pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(note.contains("user-verify"), "user-verify marker: {note}");
    }

    #[test]
    fn stop_classifies_from_the_dispatch_time_snapshot_not_the_live_file() {
        // GATE-SPEC-SNAPSHOT-001: the acceptance recorded at dispatch is
        // the gate's basis. A task book flipped from user-verify to
        // self-check after dispatch must not downgrade the gate at stop
        // time — the row keeps review and the recorded declaration.
        let c = mem();
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gss-snap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let book = dir.join("task.md");
        std::fs::write(&book, "ship it\nacceptance: user-verify\n").unwrap();
        let tag = book.to_str().unwrap().to_string();
        record_dispatch(&c, "kode", &tag, Some("aaa")).unwrap();
        let id = c.last_insert_rowid();
        assert_eq!(dispatch_col(&c, id, "acceptance"), "user-verify");
        // The tamper: the same file now declares the weaker gate.
        std::fs::write(&book, "ship it\nacceptance: self-check\n").unwrap();
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(dispatch_col(&c, id, "state"), "review");
        assert_eq!(dispatch_col(&c, id, "acceptance"), "user-verify");
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind='review_pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(note.contains("user-verify"), "snapshot tier note: {note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_snapshot_keeps_review_with_an_explicit_note() {
        // GATE-SPEC-SNAPSHOT-001 legacy rows: a row recorded before the acceptance
        // column carried no trusted declaration. Even with a readable
        // self-check book on disk, the gate keeps review and names the
        // missing snapshot instead of direct-doning on the live file.
        let c = mem();
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gss-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let book = dir.join("old-task.md");
        std::fs::write(&book, "old work\nacceptance: self-check\n").unwrap();
        let tag = book.to_str().unwrap().to_string();
        c.execute(
            "INSERT INTO dispatches(seat, tag, baseline_head, fired_at) VALUES('kode', ?1, 'aaa', 1)",
            rusqlite::params![tag],
        )
        .unwrap();
        let id = c.last_insert_rowid();
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(dispatch_col(&c, id, "state"), "review");
        let acceptance: Option<String> = c
            .query_row(
                "SELECT acceptance FROM dispatches WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(acceptance, None, "the stop never invents a snapshot");
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind='review_pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            note.contains("no trusted acceptance snapshot"),
            "explicit note: {note}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_pass_without_evidence_is_refused() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        assert!(review_pass(&c, id, "").is_err());
        assert!(review_pass(&c, id, "   ").is_err());
        assert_eq!(dispatch_col(&c, id, "state"), "review");
    }

    /// GATE-EVIDENCE-001: evidence references must resolve, so tests that
    /// pass a real path materialize it first.
    fn touch_evidence(path: &str) {
        if let Some(dir) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(path, "evidence body").unwrap();
    }

    #[test]
    fn review_pass_records_evidence_and_done() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        touch_evidence("/tmp/fleetd-e2e/proof.txt");
        review_pass(&c, id, "/tmp/fleetd-e2e/proof.txt").unwrap();
        assert_eq!(dispatch_col(&c, id, "state"), "done");
        assert_eq!(
            dispatch_col(&c, id, "evidence_path"),
            "/tmp/fleetd-e2e/proof.txt"
        );
        // Done is terminal: a second pass must refuse.
        assert!(review_pass(&c, id, "/tmp/again.txt").is_err());
    }

    #[test]
    fn review_fail_bounces_reopens_and_records_reason() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        let escalated = review_fail(&c, id, "tests do not compile").unwrap();
        assert!(!escalated, "first rejection does not escalate");
        assert_eq!(dispatch_col(&c, id, "state"), "review_failed");
        assert_eq!(dispatch_col(&c, id, "review_note"), "tests do not compile");
        assert_eq!(dispatch_col(&c, id, "CAST(reject_count AS TEXT)"), "1");
        // Re-opened: the seat's next Stop hook must be able to re-classify.
        let finished: Option<i64> = c
            .query_row(
                "SELECT finished_at FROM dispatches WHERE id=?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(finished.is_none(), "bounced dispatch re-opens");
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind='review_rejected'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(note.contains("tests do not compile"));
    }

    #[test]
    fn review_fail_twice_escalates_to_orchestrator() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        assert!(!review_fail(&c, id, "wrong repo").unwrap());
        // Seat re-submits: baseline aaa, head still advanced → completed again.
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("ccc".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(dispatch_col(&c, id, "state"), "review");
        assert!(
            review_fail(&c, id, "still wrong repo").unwrap(),
            "second rejection escalates"
        );
        assert_eq!(dispatch_col(&c, id, "CAST(reject_count AS TEXT)"), "2");
        assert_eq!(event_count(&c, "review_escalated"), 1);
    }

    #[test]
    fn review_faces_reject_non_review_states() {
        let c = mem();
        // Active dispatch never entered review.
        record_dispatch(&c, "kode", "kode-x-001", Some("aaa")).unwrap();
        let id: i64 = c
            .query_row("SELECT id FROM dispatches WHERE seat='kode'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(review_pass(&c, id, "/tmp/x").is_err());
        assert!(review_fail(&c, id, "nope").is_err());
        // Unknown id.
        assert!(review_pass(&c, 9999, "/tmp/x").is_err());
        assert!(review_fail(&c, 9999, "nope").is_err());
    }

    #[test]
    fn stale_pass_after_fail_is_refused_and_keeps_the_bounce() {
        // GATE-STATE-RACE-001: pass and reject racing the same parked
        // dispatch — the loser must be a conflict that leaves the winner's
        // state, note and evidence untouched.
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        review_fail(&c, id, "tests do not compile").unwrap();
        // The reference resolves: the refusal is the CAS conflict, not a
        // missing file.
        touch_evidence("/tmp/late-pass.txt");
        assert!(review_pass(&c, id, "/tmp/late-pass.txt").is_err());
        assert_eq!(dispatch_col(&c, id, "state"), "review_failed");
        assert_eq!(dispatch_col(&c, id, "review_note"), "tests do not compile");
        let evidence: Option<String> = c
            .query_row(
                "SELECT evidence_path FROM dispatches WHERE id=?1",
                rusqlite::params![id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(evidence, None, "the losing pass wrote nothing");
        assert_eq!(dispatch_col(&c, id, "CAST(reject_count AS TEXT)"), "1");
    }

    #[test]
    fn stale_fail_after_pass_is_refused_without_events() {
        // GATE-STATE-RACE-001: the rejection lost the race against a pass —
        // refused, and no review_rejected/escalated event may fire on a
        // verdict that never applied.
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        touch_evidence("/tmp/fleetd-e2e/proof.txt");
        review_pass(&c, id, "/tmp/fleetd-e2e/proof.txt").unwrap();
        assert!(review_fail(&c, id, "late reject").is_err());
        assert_eq!(dispatch_col(&c, id, "state"), "done");
        assert_eq!(dispatch_col(&c, id, "CAST(reject_count AS TEXT)"), "0");
        assert_eq!(event_count(&c, "review_rejected"), 0);
        assert_eq!(event_count(&c, "review_escalated"), 0);
    }

    #[test]
    fn bounced_dispatch_reclassifies_on_next_verdict() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        review_fail(&c, id, "incomplete").unwrap();
        // Next stop is partial (dirty tree): legacy semantics close it, no review.
        ingest(
            &c,
            &SeatEvent {
                seat: "kode".into(),
                head: Some("bbb".into()),
                open: Some(2),
                blocked: Some(0),
                dirty: Some(2),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(dispatch_col(&c, id, "state"), "done");
        assert_eq!(dispatch_col(&c, id, "outcome"), "partial");
        // A later completed stop re-enters review through the gate.
        let id2 = dispatch_in_review(&c, "falcon", "falcon-t");
        review_fail(&c, id2, "again").unwrap();
        ingest(
            &c,
            &SeatEvent {
                seat: "falcon".into(),
                head: Some("ddd".into()),
                open: Some(0),
                blocked: Some(0),
                dirty: Some(0),
                kind: "stop".into(),
                attempt: None,
            },
        )
        .unwrap();
        assert_eq!(dispatch_col(&c, id2, "state"), "review");
    }

    #[test]
    fn review_list_and_counts_surface_the_backlog() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        dispatch_in_review(&c, "falcon", "falcon-docs\nacceptance: self-check"); // lands done
        let counts = review_counts_by_seat(&c).unwrap();
        assert_eq!(counts, vec![("kode".to_string(), 1)]);
        let rows = review_list(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].seat, "kode");
        assert_eq!(rows[0].state, "review");
        assert_eq!(rows[0].baseline_head.as_deref(), Some("aaa"));
        assert_eq!(rows[0].head_at_finish.as_deref(), Some("bbb"));
        assert_eq!(rows[0].reject_count, 0);
    }

    #[test]
    fn review_stale_alerts_fire_once_per_dispatch() {
        let c = mem();
        let id = dispatch_in_review(&c, "kode", "kode-x-001");
        // Fresh review: nothing stale.
        assert!(review_stale_alerts(&c).unwrap().is_empty());
        // Age the review past 24h.
        let old = now_secs() - 25 * 3600;
        c.execute(
            "UPDATE dispatches SET finished_at=?1 WHERE id=?2",
            rusqlite::params![old, id],
        )
        .unwrap();
        assert_eq!(review_stale_alerts(&c).unwrap(), vec![id]);
        assert_eq!(event_count(&c, "review_stale"), 1);
        // Dedupe: the second sweep must not re-alert.
        assert!(review_stale_alerts(&c).unwrap().is_empty());
        assert_eq!(event_count(&c, "review_stale"), 1);
    }
}

/// One presence row (FLEETD-PRESENCE-001): current liveness of a seat as
/// reconciled from its transcript tail and pane capture.
#[derive(Debug, Clone)]
pub struct PresenceRow {
    pub seat: String,
    pub state: String,
    pub open: i64,
    pub blocked: i64,
    pub last_event_ts: Option<i64>,
    pub last_commit: Option<i64>,
}

/// Upsert one reconciled presence row. All signals are passed by the caller
/// (the scheduler owns tmux/transcript IO); this function only persists.
#[allow(clippy::too_many_arguments)]
pub fn presence_upsert(
    c: &Connection,
    seat: &str,
    state: &str,
    transcript_path: Option<&str>,
    last_event_ts: Option<i64>,
    last_output_ts: Option<i64>,
    pending_tool_use: bool,
    open_todos: i64,
    blocked_todos: i64,
    updated_at: i64,
) -> Result<()> {
    c.execute(
        "INSERT INTO presence (seat, state, transcript_path, last_event_ts,
             last_output_ts, pending_tool_use, open_todos, blocked_todos, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(seat) DO UPDATE SET
             state=excluded.state, transcript_path=excluded.transcript_path,
             last_event_ts=excluded.last_event_ts, last_output_ts=excluded.last_output_ts,
             pending_tool_use=excluded.pending_tool_use, open_todos=excluded.open_todos,
             blocked_todos=excluded.blocked_todos, updated_at=excluded.updated_at",
        rusqlite::params![
            seat,
            state,
            transcript_path,
            last_event_ts,
            last_output_ts,
            i64::from(pending_tool_use),
            open_todos,
            blocked_todos,
            updated_at
        ],
    )?;
    Ok(())
}

/// Read presence rows in seat order. `state` filters when non-empty.
/// `last_commit` comes from the most recent event for that seat (the ledger
/// already records lifecycle events there), not from transcript IO.
pub fn presence_rows(c: &Connection, state_filter: &str) -> Result<Vec<PresenceRow>> {
    let mut st = c.prepare(
        "SELECT p.seat, p.state, p.open_todos, p.blocked_todos, p.last_event_ts,
                (SELECT MAX(e.ts) FROM events e WHERE e.seat = p.seat) AS last_commit
         FROM presence p
         WHERE (?1 = '' OR p.state = ?1)
         ORDER BY p.seat",
    )?;
    let rows = st.query_map([state_filter], |r| {
        Ok(PresenceRow {
            seat: r.get(0)?,
            state: r.get(1)?,
            open: r.get(2)?,
            blocked: r.get(3)?,
            last_event_ts: r.get(4)?,
            last_commit: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// One fleet-memory note (FLEETD-MEM-001, docs/agent-support.md §4.2): a
/// structured note any writer (hermes / fleetd / a seat) attaches under a
/// convention key, e.g. `seat:kode:blocker:KODE-WINPKG-001`. This is the
/// storage + convention face only; retrieval mechanisms come later.
#[derive(Debug, Clone)]
pub struct MemoryRow {
    pub key: String,
    /// Owning seat (None = fleet-global note).
    pub seat: Option<String>,
    /// Free-form tag (blocker / decision / credgap / ...).
    pub tag: Option<String>,
    pub content: String,
    /// Writer identity (hermes / fleetd / seat:<name>).
    pub source: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Upsert one memory note. UNIQUE(key) conflict updates seat/tag/content/
/// source/updated_at; created_at keeps the first-write time.
#[allow(clippy::too_many_arguments)]
pub fn memory_put(
    c: &Connection,
    key: &str,
    seat: Option<&str>,
    tag: Option<&str>,
    content: &str,
    source: Option<&str>,
) -> Result<()> {
    let now = now_secs();
    c.execute(
        "INSERT INTO memory(key,seat,tag,content,source,created_at,updated_at)
         VALUES(?1,?2,?3,?4,?5,?6,?6)
         ON CONFLICT(key) DO UPDATE SET
             seat=excluded.seat, tag=excluded.tag, content=excluded.content,
             source=excluded.source, updated_at=excluded.updated_at",
        rusqlite::params![key, seat, tag, content, source, now],
    )?;
    Ok(())
}

const MEMORY_COLS: &str = "key,seat,tag,content,source,created_at,updated_at";

fn memory_row(r: &rusqlite::Row) -> rusqlite::Result<MemoryRow> {
    Ok(MemoryRow {
        key: r.get(0)?,
        seat: r.get(1)?,
        tag: r.get(2)?,
        content: r.get(3)?,
        source: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
    })
}

/// Fetch one note by exact key.
pub fn memory_get(c: &Connection, key: &str) -> Result<Option<MemoryRow>> {
    let mut st = c.prepare(&format!("SELECT {MEMORY_COLS} FROM memory WHERE key = ?1"))?;
    let row = st
        .query_row(rusqlite::params![key], memory_row)
        .optional()?;
    Ok(row)
}

/// List notes newest-update first. Seat and tag are independent optional
/// filters (seat filter matches only notes owned by that seat — global
/// notes with NULL seat are excluded from seat-scoped lists).
pub fn memory_list(
    c: &Connection,
    seat: Option<&str>,
    tag: Option<&str>,
    limit: i64,
) -> Result<Vec<MemoryRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {MEMORY_COLS} FROM memory
         WHERE (?1 IS NULL OR seat = ?1) AND (?2 IS NULL OR tag = ?2)
         ORDER BY updated_at DESC LIMIT ?3"
    ))?;
    let rows = st
        .query_map(rusqlite::params![seat, tag, limit], memory_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Delete one note by key. Returns true when a row was removed.
pub fn memory_delete(c: &Connection, key: &str) -> Result<bool> {
    let n = c.execute("DELETE FROM memory WHERE key = ?1", [key])?;
    Ok(n > 0)
}

/// Per-seat note counts (for the /v1/fleet face: each seat row carries its
/// memory count so dashboards read it without a second round-trip).
pub fn memory_seat_counts(c: &Connection) -> Result<Vec<(String, i64)>> {
    let mut st = c.prepare(
        "SELECT seat, COUNT(*) FROM memory
         WHERE seat IS NOT NULL GROUP BY seat ORDER BY seat",
    )?;
    let rows = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Dispatches fired but not yet finished — the "is fleetd working" signal
/// that drives the tray rotation speed (2026-11-27 user order: the icon
/// turns slowly while tasks run).
pub fn in_flight_count() -> i64 {
    let c = match open() {
        Ok(c) => c,
        Err(_) => return 0,
    };
    in_flight_count_at(&c)
}

/// [`in_flight_count`] against an explicit connection — the testable core
/// (same seam as [`open_at`] beside [`open`]): the summary contract test
/// drives this against a scratch ledger instead of racing the env, and the
/// summary/status faces read the exact same count the tray title shows
/// (TRAY-COUNT-001).
pub fn in_flight_count_at(c: &Connection) -> i64 {
    c.query_row(
        "SELECT COUNT(*) FROM dispatches WHERE finished_at IS NULL",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
}

/// DASH-TRUTH-001 ③: a finished dispatch row whose finished_at never
/// landed reads as in-flight forever — both `in_flight_count_at` and the
/// per-seat current_task lookup key on `finished_at IS NULL`. Field
/// evidence (2026-12-05): 31 state='done' rows with finished_at NULL, the
/// oldest 8 days back, inflated the board's in-flight count to 32 while
/// exactly one row was flying. One normalization pass stamps the missing
/// finish time with the pass's now; the state column already said the row
/// was over. Idempotent: a second pass finds nothing. Returns stamped
/// rows.
pub fn normalize_dispatch_finishes(c: &Connection, now: i64) -> Result<usize> {
    let n = c.execute(
        "UPDATE dispatches SET finished_at=?1 \
         WHERE finished_at IS NULL AND state IN ('done','review_failed')",
        [now],
    )?;
    Ok(n)
}

// --- schema versioning tests (FLEETD-DBMETA-001) ---

#[cfg(test)]
mod migration_tests {
    use super::*;

    fn table_exists(c: &Connection, name: &str) -> bool {
        c.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            rusqlite::params![name],
            |_| Ok(true),
        )
        .optional()
        .unwrap()
        .unwrap_or(false)
    }

    fn has_col(c: &Connection, table: &str, col: &str) -> bool {
        c.prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<Vec<String>, _>>()
            .unwrap()
            .iter()
            .any(|x| x == col)
    }

    fn stamped_version(c: &Connection) -> i64 {
        get_meta(c, META_SCHEMA_VERSION)
            .unwrap()
            .expect("schema_version meta row must exist after migrate")
            .parse()
            .unwrap()
    }

    #[test]
    fn fresh_db_reaches_latest_version() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        assert_eq!(stamped_version(&c), SCHEMA_VERSION);
        for table in [
            "meta",
            "tasks",
            "seats",
            "jobs",
            "job_runs",
            "events",
            "dispatches",
            "presence",
            "memory",
            "task_queue",
            "task_watch",
        ] {
            assert!(table_exists(&c, table), "table {table} must exist");
        }
        // Latest-version schema carries every dimension the faces read.
        assert!(has_col(&c, "seats", "executor"));
        assert!(has_col(&c, "dispatches", "state"));
        assert!(has_col(&c, "dispatches", "reject_count"));
        assert!(has_col(&c, "events", "note"));
        assert!(has_col(&c, "task_queue", "claimed_by"));
        assert!(has_col(&c, "task_queue", "heartbeat_at"));
        assert!(has_col(&c, "task_queue", "evidence_path"));
    }

    #[test]
    fn legacy_metaless_db_migrates_without_duplicate_column_errors() {
        // Pre-versioning database shape: all current tables/columns (the old
        // try-ALTER era already applied them) but no meta table. Blind ALTERs
        // would die on "duplicate column name" — the presence guards are what
        // make replaying v2..v4 safe here.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE seats (seat TEXT PRIMARY KEY, cwd TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'idle', current_tag TEXT,
                baseline_head TEXT, updated_at INTEGER NOT NULL,
                stopped_by TEXT, stopped_at INTEGER,
                executor TEXT NOT NULL DEFAULT 'tmux');
             CREATE TABLE dispatches (id INTEGER PRIMARY KEY AUTOINCREMENT,
                seat TEXT NOT NULL, tag TEXT NOT NULL, fired_at INTEGER NOT NULL,
                baseline_head TEXT, finished_at INTEGER, outcome TEXT,
                head_at_finish TEXT, open_at_finish INTEGER, dirty_at_finish INTEGER,
                note TEXT, state TEXT NOT NULL DEFAULT 'active', acceptance TEXT,
                evidence_path TEXT, review_note TEXT,
                reject_count INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL, seat TEXT NOT NULL, head TEXT,
                open_count INTEGER, dirty_count INTEGER, kind TEXT, verdict TEXT,
                note TEXT);
             INSERT INTO dispatches (seat, tag, fired_at, finished_at, state)
                VALUES ('kode', 'old-task', 1, 2, 'active');",
        )
        .unwrap();
        migrate(&c).unwrap();
        assert_eq!(stamped_version(&c), SCHEMA_VERSION);
        // No column got duplicated and the legacy row survived untouched.
        let (n, state): (i64, String) = c
            .query_row("SELECT COUNT(*), MAX(state) FROM dispatches", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(n, 1);
        // Backfill marks the finished legacy row done (old try-ALTER behavior).
        assert_eq!(state, "done");
    }

    #[test]
    fn legacy_baseline_db_gains_missing_columns_and_backfills() {
        // Oldest legacy shape: baseline tables only, no gate columns at all.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE dispatches (id INTEGER PRIMARY KEY AUTOINCREMENT,
                seat TEXT NOT NULL, tag TEXT NOT NULL, fired_at INTEGER NOT NULL,
                baseline_head TEXT, finished_at INTEGER, outcome TEXT,
                head_at_finish TEXT, open_at_finish INTEGER, dirty_at_finish INTEGER,
                note TEXT);
             CREATE TABLE seats (seat TEXT PRIMARY KEY, cwd TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'idle', current_tag TEXT,
                baseline_head TEXT, updated_at INTEGER NOT NULL);
             CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts INTEGER NOT NULL, seat TEXT NOT NULL, head TEXT,
                open_count INTEGER, dirty_count INTEGER, kind TEXT, verdict TEXT);
             INSERT INTO dispatches (seat, tag, fired_at, finished_at)
                VALUES ('a', 'done-old', 1, 2);
             INSERT INTO dispatches (seat, tag, fired_at) VALUES ('b', 'open-old', 3);",
        )
        .unwrap();
        migrate(&c).unwrap();
        assert_eq!(stamped_version(&c), SCHEMA_VERSION);
        for col in ["stopped_by", "stopped_at", "executor"] {
            assert!(has_col(&c, "seats", col), "seats.{col} must be added");
        }
        for col in [
            "state",
            "acceptance",
            "evidence_path",
            "review_note",
            "reject_count",
        ] {
            assert!(
                has_col(&c, "dispatches", col),
                "dispatches.{col} must be added"
            );
        }
        assert!(has_col(&c, "events", "note"));
        // Backfill: the finished legacy row reads done; the in-flight one
        // keeps the active default.
        let states: Vec<String> = c
            .prepare("SELECT state FROM dispatches ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(states, vec!["done".to_string(), "active".to_string()]);
    }

    #[test]
    fn failed_migration_rolls_back_version_and_ddl() {
        // Synthetic migrations drive the failure path: v2 fails midway after
        // creating a table; the transaction must leave version AND DDL at v1.
        let c = Connection::open_in_memory().unwrap();
        let boom: fn(&Connection) -> Result<()> = |c| {
            c.execute_batch("CREATE TABLE should_rollback (id INTEGER);")?;
            anyhow::bail!("deliberate failure mid-migration")
        };
        let list = &[
            Migration {
                version: 1,
                description: "ok step",
                up: |c: &Connection| Ok(c.execute_batch("CREATE TABLE stayed (id INTEGER);")?),
            },
            Migration {
                version: 2,
                description: "boom step",
                up: boom,
            },
        ];
        let err = run_migrations(&c, list).unwrap_err();
        assert!(err.to_string().contains("boom step"));
        assert_eq!(stamped_version(&c), 1, "failed step must not stamp");
        assert!(table_exists(&c, "stayed"), "v1 committed");
        assert!(
            !table_exists(&c, "should_rollback"),
            "failed step's DDL must roll back"
        );
        assert_eq!(schema_history(&c).unwrap().len(), 1);
        // Recovery: fixing the step and re-running completes the upgrade.
        let fixed = &[
            Migration {
                version: 1,
                description: "ok step",
                up: |c: &Connection| Ok(c.execute_batch("CREATE TABLE stayed (id INTEGER);")?),
            },
            Migration {
                version: 2,
                description: "fixed step",
                up: |c: &Connection| Ok(c.execute_batch("CREATE TABLE fine (id INTEGER);")?),
            },
        ];
        run_migrations(&c, fixed).unwrap();
        assert_eq!(stamped_version(&c), 2);
        assert!(table_exists(&c, "fine"));
        assert_eq!(schema_history(&c).unwrap().len(), 2);
    }

    #[test]
    fn downgrade_is_refused() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        // A binary older than the database's writer must refuse, not improvise.
        set_meta(&c, META_SCHEMA_VERSION, &(SCHEMA_VERSION + 1).to_string()).unwrap();
        let err = migrate(&c).unwrap_err();
        assert!(err.to_string().contains("downgrade not supported"));
        // The refusal is typed (MCP-SCHEMA-STALE): a running face must be
        // able to tell this case from any other open failure, also through
        // the context wrapper open() adds.
        assert_eq!(
            schema_newer(&err),
            Some(SchemaNewer {
                current: SCHEMA_VERSION + 1,
                supported: SCHEMA_VERSION
            })
        );
        assert_eq!(
            err.to_string(),
            format!(
                "database schema version {} is newer than this fleetd supports ({SCHEMA_VERSION}); \
                 downgrade not supported — update fleetd instead of rolling the binary back",
                SCHEMA_VERSION + 1
            )
        );
        let wrapped = migrate(&c).with_context(|| format!("migrate ledger {}", "/x/db"));
        assert!(schema_newer(&wrapped.unwrap_err()).is_some());
        // Any other failure does not masquerade as the stale case.
        assert_eq!(schema_newer(&anyhow::anyhow!("boom")), None);
        // The refusal must not have touched history or the version stamp.
        assert_eq!(stamped_version(&c), SCHEMA_VERSION + 1);
        assert_eq!(schema_history(&c).unwrap().len(), MIGRATIONS.len() as usize);
    }

    #[test]
    fn migrate_is_idempotent() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let v1 = stamped_version(&c);
        let h1 = schema_history(&c).unwrap();
        migrate(&c).unwrap();
        assert_eq!(stamped_version(&c), v1);
        assert_eq!(schema_history(&c).unwrap(), h1);
    }

    #[test]
    fn history_records_every_migration() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let history = schema_history(&c).unwrap();
        assert_eq!(history.len(), MIGRATIONS.len());
        for (record, m) in history.iter().zip(MIGRATIONS.iter()) {
            assert_eq!(record.version, m.version);
            assert_eq!(record.description, m.description);
            assert!(record.applied_at > 0);
        }
        // Versions ascend without gaps — the framework's core invariant.
        let versions: Vec<i64> = history.iter().map(|r| r.version).collect();
        let expected: Vec<i64> = MIGRATIONS.iter().map(|m| m.version).collect();
        assert_eq!(versions, expected);
    }

    /// VERSION-NEGOT-001 schema half: a db a version ahead of this binary
    /// opens read-only instead of failing every face. Reads answer, writes
    /// fail explicitly, and the degraded state is visible.
    #[test]
    fn newer_schema_opens_read_only_and_writes_fail() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-ledger-degraded-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ledger.db");
        // A healthy v17 database, then stamped one version ahead — the same
        // state a newer binary leaves behind after it migrates.
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
            migrate(&c).unwrap();
            set_meta(&c, META_SCHEMA_VERSION, &(SCHEMA_VERSION + 1).to_string()).unwrap();
        }
        let c = open_at(&path).expect("newer db opens degraded, not fails");
        // Reads answer.
        assert_eq!(schema_version(&c).unwrap(), SCHEMA_VERSION + 1);
        assert!(get_meta(&c, META_SCHEMA_VERSION).unwrap().is_some());
        // Writes refuse at SQLite level (query_only), not silently no-op.
        let err = set_meta(&c, "x", "y").unwrap_err().to_string();
        assert!(err.contains("readonly") || err.contains("read-only"), "{err}");
        // The degraded verdict is process-visible (OnceLock: set by the
        // open above; this test owns the process's only degraded open).
        assert_eq!(schema_degraded(), Some((SCHEMA_VERSION + 1, SCHEMA_VERSION)));
        drop(c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_row_reads_the_row_a_ledger_id_printed() {
        // BOARD-R1 ledger mock: the status face takes the id from the
        // dispatch's `LEDGER id=` line; a row inserted by the same shape
        // `record_dispatch_row` writes must come back whole.
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let now = 1796425360;
        c.execute(
            "INSERT INTO tasks (id, host, repo, task_file, state, created_at)
             VALUES (?1, 'imac', 'kode', '/home/cui/.hermes/cache/scratch/tasks/kode.md', 'dispatched', ?2)",
            rusqlite::params!["1796425360-kode", now],
        )
        .unwrap();
        let row = task_row(&c, "1796425360-kode")
            .unwrap()
            .expect("the row the LEDGER line named");
        assert_eq!(row.id, "1796425360-kode");
        assert_eq!(row.host, "imac");
        assert_eq!(row.repo, "kode");
        assert_eq!(row.state, "dispatched");
        assert_eq!(row.created_at, now);
        assert_eq!(row.finished_at, None);
        assert_eq!(row.kind, None);
        // Unknown ids read None, not an error.
        assert!(task_row(&c, "no-such-id").unwrap().is_none());
        // A relay exec request shares the table; the face refuses it
        // upstream, the reader still returns the row.
        c.execute(
            "INSERT INTO tasks (id, host, repo, task_file, state, created_at, kind)
             VALUES ('j-exec', 'imac', 'kode', 'x', 'dispatched', 1, 'exec')",
            [],
        )
        .unwrap();
        let exec = task_row(&c, "j-exec").unwrap().unwrap();
        assert_eq!(exec.kind.as_deref(), Some("exec"));
    }

    /// Seed one dispatched tasks row; the shape `record_dispatch_row` writes.
    fn seed_task(c: &Connection, id: &str, host: &str, repo: &str, created_at: i64) {
        c.execute(
            "INSERT INTO tasks (id, host, repo, task_file, state, created_at)
             VALUES (?1, ?2, ?3, 'x', 'dispatched', ?4)",
            rusqlite::params![id, host, repo, created_at],
        )
        .unwrap();
    }

    #[test]
    fn close_task_done_is_exactly_once_and_guards_the_state() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        seed_task(&c, "100-kode", "imac", "kode", 1000);
        assert!(close_task_done(&c, "100-kode", 2000).unwrap(), "first close flips it");
        let row = task_row(&c, "100-kode").unwrap().unwrap();
        assert_eq!(row.state, "done");
        assert_eq!(row.finished_at, Some(2000));
        // BOARD-R3 idempotence: the callback and the reaper can race the
        // same row — the second arrival finds nothing in 'dispatched'.
        assert!(!close_task_done(&c, "100-kode", 3000).unwrap());
        assert_eq!(task_row(&c, "100-kode").unwrap().unwrap().finished_at, Some(2000),
            "a second close must not restamp the row");
        // Unknown ids and rows already terminal report the miss, not an error.
        assert!(!close_task_done(&c, "no-such", 1).unwrap());
    }

    #[test]
    fn stale_task_rows_respect_grace_state_and_limit() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let now = 10_000;
        seed_task(&c, "100-old-a", "imac", "kode", now - 2000); // candidate, oldest
        seed_task(&c, "200-old-b", "imac", "kode", now - 1000); // candidate
        seed_task(&c, "300-fresh", "imac", "kode", now - 10); // too young: skipped
        c.execute(
            "INSERT INTO tasks (id, host, repo, task_file, state, created_at, finished_at)
             VALUES ('400-done', 'imac', 'kode', 'x', 'done', 100, 200)",
            [],
        )
        .unwrap(); // already closed: skipped
        c.execute(
            "INSERT INTO tasks (id, host, repo, task_file, state, created_at, kind)
             VALUES ('500-exec', 'imac', 'kode', 'x', 'dispatched', 100, 'exec')",
            [],
        )
        .unwrap(); // relay exec request: not a dispatch, never reaped
        let rows = stale_task_rows(&c, now, 900, 100).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["100-old-a", "200-old-b"],
            "grace filters the fresh row, state filters done, kind filters exec, oldest first"
        );
        // The cap keeps one tick from probing a whole backlog.
        assert_eq!(stale_task_rows(&c, now, 900, 1).unwrap().len(), 1);
    }

    #[test]
    fn active_task_for_repo_names_the_flying_row_only() {
        // BOARD-R4: the dispatch gate's question — does this repo already
        // have an open job? Only 'dispatched' counts, the newest wins, and
        // other repos are invisible.
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        assert_eq!(active_task_for_repo(&c, "kode").unwrap(), None, "empty ledger");
        seed_task(&c, "100-old", "imac", "kode", 1000);
        seed_task(&c, "200-new", "imac", "kode", 2000);
        seed_task(&c, "300-other", "work-runner", "rillane", 3000);
        let (id, created) = active_task_for_repo(&c, "kode").unwrap().unwrap();
        assert_eq!(id, "200-new", "newest open row of the repo");
        assert_eq!(created, 2000);
        // Closing the newest makes the older open row the flying one again —
        // the gate follows the ledger, not a shadow list.
        close_task_done(&c, "200-new", 4000).unwrap();
        assert_eq!(active_task_for_repo(&c, "kode").unwrap().unwrap().0, "100-old");
        close_task_done(&c, "100-old", 4001).unwrap();
        assert_eq!(active_task_for_repo(&c, "kode").unwrap(), None, "all closed");
    }

    #[cfg(unix)]
    fn reap_host(scratch: &std::path::Path) -> fleetd_core::config::Host {
        fleetd_core::config::Host {
            name: "reap-host".into(),
            ssh: "local".into(),
            max_concurrent: 1,
            os: "linux".into(),
            workdir: String::new(),
            scratch: scratch.to_string_lossy().to_string(),
            cleanup_hours: 0,
            jump: String::new(),
            iroh_id: None,
            repo: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn age_file(path: &std::path::Path, epoch: i64) {
        std::process::Command::new("touch")
            .args(["-d", &format!("@{epoch}")])
            .arg(path)
            .status()
            .expect("touch");
    }

    #[cfg(unix)]
    #[test]
    fn close_stale_tasks_closes_a_quiet_group_and_keeps_a_warm_one() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let dir = std::env::temp_dir().join(format!("b3-reap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = vec![reap_host(&dir)];
        let now = 2_000_000_i64;
        // repo "stale": two dispatched rows share one quiet log — both close.
        std::fs::write(dir.join("fleetd-stale.log"), "finished\n").unwrap();
        age_file(&dir.join("fleetd-stale.log"), 1_000_000);
        seed_task(&c, "100-stale-a", "reap-host", "stale", now - 3600);
        seed_task(&c, "101-stale-b", "reap-host", "stale", now - 3500);
        // repo "warm": a live run's log, fresh — the group survives.
        std::fs::write(dir.join("fleetd-warm.log"), "working\n").unwrap();
        seed_task(&c, "200-warm", "reap-host", "warm", now - 3600);
        // A host the config does not name: no signal, no close — unless the
        // row is past the hard age (DASH-TRUTH-001 ③): a live turn never
        // runs two days, so the ancient one skips and the young one stays.
        seed_task(&c, "300-ghost", "no-such-host", "ghost", now - 3600);
        seed_task(&c, "400-ancient-ghost", "no-such-host", "ghost", now - 200_000);
        // A reachable host whose log is gone entirely (scratch cleanup):
        // same no-signal rule — past the hard age skips, young stays.
        seed_task(&c, "500-nolog-old", "reap-host", "nolog", now - 200_000);
        seed_task(&c, "600-nolog-young", "reap-host", "nolog", now - 3600);

        let closed = close_stale_tasks(
            &c,
            &hosts,
            now,
            fleetd_core::jobstatus::STALE_DONE_SECS,
            48 * 3600,
            100,
        )
        .unwrap();
        let mut got = closed.clone();
        got.sort();
        assert_eq!(
            got,
            vec![
                "100-stale-a".to_string(),
                "101-stale-b".to_string(),
                "400-ancient-ghost".to_string(),
                "500-nolog-old".to_string(),
            ],
            "quiet log + past-hard-age unsignalled close; {closed:?}"
        );
        assert_eq!(
            task_row(&c, "100-stale-a").unwrap().unwrap().state,
            "skipped",
            "the reaper skips: no finish report was ever seen"
        );
        assert_eq!(task_row(&c, "400-ancient-ghost").unwrap().unwrap().state, "skipped");
        assert_eq!(task_row(&c, "500-nolog-old").unwrap().unwrap().state, "skipped");
        assert_eq!(task_row(&c, "200-warm").unwrap().unwrap().state, "dispatched");
        assert_eq!(task_row(&c, "600-nolog-young").unwrap().unwrap().state, "dispatched");
        assert_eq!(
            task_row(&c, "300-ghost").unwrap().unwrap().state,
            "dispatched",
            "young and unsignalled stays for a later pass"
        );
        // Idempotence across ticks: the second pass finds nothing to close.
        assert!(close_stale_tasks(
            &c,
            &hosts,
            now,
            fleetd_core::jobstatus::STALE_DONE_SECS,
            48 * 3600,
            100,
        )
        .unwrap()
        .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_stamps_done_rows_that_never_got_a_finish_time() {
        // DASH-TRUTH-001 ③: 31 field rows read state='done' with
        // finished_at NULL — in_flight counted the corpses. One pass stamps
        // them; terminal-but-pending states (review) and live rows stay.
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let now = 5_000;
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at, state) VALUES ('kode','k1',100,'done')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at, state, finished_at) VALUES ('kode','k2',200,'done',300)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at, state) VALUES ('kode','k3',400,'review')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at, state) VALUES ('kode','k4',500,'active')",
            [],
        )
        .unwrap();
        assert_eq!(normalize_dispatch_finishes(&c, now).unwrap(), 1);
        assert_eq!(in_flight_count_at(&c), 2, "review + active still fly");
        assert_eq!(normalize_dispatch_finishes(&c, now).unwrap(), 0, "idempotent");
    }
}
