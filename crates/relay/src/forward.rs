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
    /// AGENT-F2: set when this dispatch is an exec request (task_text
    /// stays empty); the ship runs the command and reports a structured
    /// ExecResult on the next beat. Absent = an agent task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec: Option<ExecRequest>,
    /// VAULT-002: set when this dispatch is a secret delivery (task_text
    /// stays empty, payload is sealed to the ship's key); the ship opens
    /// it and lands the values in its file vault, answering a
    /// SecretResult on the next beat. Absent = an agent task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<SecretDeliver>,
}

/// AGENT-F2: a typed exec request — the ship runs `cmd` (bounded by
/// timeout_secs) and answers with an ExecResult on the next beat.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExecRequest {
    pub cmd: String,
    #[serde(default)]
    pub workdir: String,
    #[serde(default = "exec_default_timeout")]
    pub timeout_secs: u64,
    /// Ship-local paths to tar into the bundle pushed back on completion.
    #[serde(default)]
    pub collect: Vec<String>,
}

/// VAULT-002: one distributed secret as it rides the pull exchange — the
/// reference (IDENTITY/ITEM/FIELD, validated flagship-side) and the value
/// sealed to the ship's registered public key, base64. Only ciphertext
/// crosses this type: the flagship holds the plaintext in memory long
/// enough to seal, then drops it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SecretItem {
    pub reference: String,
    pub sealed: String,
}

/// VAULT-002: the typed payload of a `secret` pull dispatch — a batch of
/// sealed items the ship opens with its own private half and lands at
/// `~/.fleetd/secrets/<identity>/<item>/<field>` (0600).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SecretDeliver {
    pub items: Vec<SecretItem>,
}

/// VAULT-002: the ship's per-delivery answer — how many items landed and
/// the per-item failure shapes (references and stages, no values).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SecretResult {
    pub id: String,
    pub applied: usize,
    #[serde(default)]
    pub errors: Vec<String>,
}

fn exec_default_timeout() -> u64 {
    120
}

/// The ship's structured answer for one exec request (AGENT-F2).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ExecResult {
    pub id: String,
    /// Process exit code; null = killed by the timeout or failed to spawn.
    pub exit: Option<i32>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub stdout_tail: String,
    #[serde(default)]
    pub stderr_tail: String,
    #[serde(default)]
    pub dur_ms: u64,
    /// Ship-local bundle path (the collect paths tarred), if any.
    #[serde(default)]
    pub bundle_path: Option<String>,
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
        let (task_file, repo, kind, payload): (String, String, Option<String>, Option<String>) =
            c.query_row(
                "SELECT task_file, repo, kind, payload FROM tasks WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        // AGENT-F2: exec rows carry their typed request in `payload` and
        // never read a task file; VAULT-002: secret rows carry the sealed
        // batch the same way; agent tasks keep the file-backed shape.
        let mut exec = None;
        let mut secret = None;
        match kind.as_deref() {
            Some("exec") => {
                let raw = payload.unwrap_or_default();
                exec = Some(
                    serde_json::from_str(&raw)
                        .with_context(|| format!("parse exec payload for {id}"))?,
                );
            }
            Some("secret") => {
                let raw = payload.unwrap_or_default();
                secret = Some(
                    serde_json::from_str(&raw)
                        .with_context(|| format!("parse secret payload for {id}"))?,
                );
            }
            _ => {}
        }
        let text = if exec.is_none() && secret.is_none() {
            std::fs::read_to_string(&task_file).unwrap_or_default()
        } else {
            String::new()
        };
        let _ = register::bump_pulls(seat);
        return Ok(Some(PullDispatch {
            id,
            task_text: text,
            repo,
            exec,
            secret,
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

/// Queue an exec request for a ship (AGENT-F2): the typed command rides
/// the same pull exchange as agent tasks — claimed on heartbeat, acked
/// `launched`, answered with a structured ExecResult, reclaimed if the
/// response is lost. The task id comes back for tracking.
pub fn queue_exec(seat: &str, req: &ExecRequest) -> Result<String> {
    if req.cmd.trim().is_empty() {
        anyhow::bail!("exec request needs a command");
    }
    let c = db()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let id = format!("exec-{}-{now}", uuid_lite());
    let payload = serde_json::to_string(req).with_context(|| "encode exec payload")?;
    c.execute(
        "INSERT INTO tasks(id,host,repo,task_file,state,created_at,kind,payload)
         VALUES(?1,?2,'','', 'pending-pull',?3,'exec',?4)",
        rusqlite::params![id, seat, now, payload],
    )
    .with_context(|| "queue exec task")?;
    let note = serde_json::json!({ "id": id, "cmd": req.cmd });
    store::ledger::record_event(&c, seat, "agent.exec.queued", None, Some(&note.to_string()))?;
    Ok(id)
}

/// Queue a secret delivery for a ship (VAULT-002, flagship side: `fleetd
/// tools config sync`). `items` carries only ciphertext — the flagship's
/// plaintext never reaches this call, so the ledger stores nothing but
/// sealed payloads. The audit event names the references, never values.
pub fn queue_secret(seat: &str, items: &[SecretItem]) -> Result<String> {
    anyhow::ensure!(
        !items.is_empty(),
        "secret delivery needs at least one item"
    );
    let c = db()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let id = format!("secret-{}-{}", now, uuid_lite());
    let payload = serde_json::to_string(&SecretDeliver {
        items: items.to_vec(),
    })
    .with_context(|| "encode secret payload")?;
    c.execute(
        "INSERT INTO tasks(id,host,repo,task_file,state,created_at,kind,payload)
         VALUES(?1,?2,'','', 'pending-pull',?3,'secret',?4)",
        rusqlite::params![id, seat, now, payload],
    )
    .with_context(|| "queue secret task")?;
    let refs: Vec<&str> = items.iter().map(|i| i.reference.as_str()).collect();
    let note = serde_json::json!({ "id": id, "refs": refs, "count": refs.len() });
    store::ledger::record_event(&c, seat, "vault.sync.queued", None, Some(&note.to_string()))?;
    Ok(id)
}

/// The ship answered a secret delivery (VAULT-002): the row settles to
/// `done` with the per-item outcome stored on the row and in the event
/// stream. Only a row still out (`dispatched`/`launched`) for that seat
/// moves — repeated answers and unknown ids are harmless no-ops.
pub(crate) fn secret_result(c: &Connection, seat: &str, res: &SecretResult) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let note = serde_json::to_string(res).unwrap_or_default();
    let changed = c.execute(
        "UPDATE tasks SET state = 'done', finished_at = ?2, result = ?3
         WHERE id = ?1 AND host = ?4 AND state IN ('dispatched','launched')",
        rusqlite::params![res.id, now, note, seat],
    )?;
    if changed > 0 {
        store::ledger::record_event(c, seat, "vault.sync.applied", None, Some(&note))?;
    }
    Ok(())
}

/// The ship answered an exec request (AGENT-F2): the row settles to
/// `done` with the structured answer stored on the row and in the event
/// stream. Only a row still out (`dispatched`/`launched`) for that seat
/// moves — repeated answers and unknown ids are harmless no-ops.
pub(crate) fn exec_result(c: &Connection, seat: &str, res: &ExecResult) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let note = serde_json::to_string(res).unwrap_or_default();
    let changed = c.execute(
        "UPDATE tasks SET state = 'done', finished_at = ?2, result = ?3
         WHERE id = ?1 AND host = ?4 AND state IN ('dispatched','launched')",
        rusqlite::params![res.id, now, note, seat],
    )?;
    if changed > 0 {
        store::ledger::record_event(c, seat, "agent.exec.done", None, Some(&note))?;
    }
    Ok(())
}
