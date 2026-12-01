//! Relay protocol and orchestration: the Heartbeat/Reply types plus the
//! heartbeat orchestration (register for registration, forward for pulls).
//! Registration details live in fleetd-register, queue details in forward.

use crate::forward::{fail_pull, pending_pull, PullDispatch};
use anyhow::{Context, Result};
use register::registry::record_heartbeat;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct Heartbeat {
    pub seat: String,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub dirty: Option<i64>,
    /// The ship can start its agent right now (binary located). false = the
    /// flagship holds this seat's pull-dispatches instead of handing them to
    /// a ship that cannot run them. Absent (older agents) counts as true.
    #[serde(default = "ready_by_default")]
    pub ready: bool,
    /// The pull-dispatch handed out last time did not start on the ship;
    /// sent on every beat until one gets through.
    #[serde(default)]
    pub launch_failed: Option<LaunchFailure>,
}

/// Why a handed-out pull-dispatch never started on the ship.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LaunchFailure {
    pub id: String,
    /// The ship's launch error (already shortened to its tail).
    pub error: String,
}

fn ready_by_default() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct HeartbeatReply {
    pub ok: bool,
    /// Pending pull-dispatch for this seat (None = nothing to do).
    pub dispatch: Option<PullDispatch>,
}

/// Handle one heartbeat: record liveness, take a launch-failure report, hand
/// back the pending dispatch (none while the ship says it is not ready).
pub fn heartbeat(raw: &str) -> Result<HeartbeatReply> {
    let hb: Heartbeat = serde_json::from_str(raw).with_context(|| "parse heartbeat JSON")?;
    if hb.seat.is_empty() || hb.seat.contains('/') {
        anyhow::bail!("invalid seat name");
    }
    record_heartbeat(&hb.seat, hb.head.clone(), hb.dirty)?;
    let c = register::registry::db()?;
    if let Some(failure) = &hb.launch_failed {
        fail_pull(&c, &hb.seat, failure)?;
    }
    let dispatch = if hb.ready {
        pending_pull(&c, &hb.seat)?
    } else {
        None
    };
    Ok(HeartbeatReply { ok: true, dispatch })
}

pub use register::alive_since;

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole pull exchange runs against one scratch ledger
    /// (`FLEETD_DB`), so the tests share a single function.
    #[test]
    fn pull_exchange_marks_unstarted_dispatches_failed_and_holds_when_not_ready() {
        let dir = std::env::temp_dir().join(format!("fleetd-relay-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let task = dir.join("task.md");
        std::fs::write(&task, "# probe\n\nreply OK\n").unwrap();
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = register::registry::db().unwrap();
        let seat = "ship-a";

        // Not ready: the queued task is held, not handed out.
        let id = crate::forward::queue_pull(seat, task.to_str().unwrap(), "repo").unwrap();
        let task_id: String = c
            .query_row("SELECT id FROM tasks WHERE rowid = ?1", [id], |r| r.get(0))
            .unwrap();
        let held = heartbeat(r#"{"seat":"ship-a","ready":false}"#).unwrap();
        assert!(held.dispatch.is_none());
        let state = |c: &rusqlite::Connection| -> String {
            c.query_row("SELECT state FROM tasks WHERE id = ?1", [&task_id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(state(&c), "pending-pull");

        // Ready: handed out and marked dispatched on the flagship.
        let got = heartbeat(r#"{"seat":"ship-a","head":"abc123","dirty":0}"#)
            .unwrap()
            .dispatch
            .expect("handed out");
        assert_eq!(got.id, task_id);
        assert_eq!(got.task_text, "# probe\n\nreply OK\n");
        assert_eq!(state(&c), "dispatched");

        // The ship could not start it: failed + an event row carrying the reason.
        heartbeat(
            &r#"{"seat":"ship-a","launch_failed":{"id":"ID","error":"claude not found on PATH or in ~/.local/bin"}}"#
                .replace("ID", &task_id),
        )
        .unwrap();
        assert_eq!(state(&c), "failed");
        let (kind, note): (String, String) = c
            .query_row(
                "SELECT kind, note FROM events WHERE seat = ?1 ORDER BY id DESC LIMIT 1",
                [seat],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "agent.launch.failed");
        assert!(
            note.contains(&task_id) && note.contains("not found"),
            "{note}"
        );

        // A report for a task that already moved on changes nothing.
        heartbeat(
            &r#"{"seat":"ship-a","launch_failed":{"id":"ID","error":"again"}}"#
                .replace("ID", &task_id),
        )
        .unwrap();
        let failures: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.launch.failed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(failures, 1);
        assert_eq!(state(&c), "failed");

        // Old agents (no `ready` field) still get dispatches.
        crate::forward::queue_pull(seat, task.to_str().unwrap(), "repo").unwrap();
        let legacy = heartbeat(r#"{"seat":"ship-a"}"#).unwrap();
        assert!(legacy.dispatch.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn heartbeat_rejects_a_bad_seat() {
        assert!(heartbeat(r#"{"seat":"a/b"}"#).is_err());
        assert!(heartbeat(r#"{"seat":""}"#).is_err());
    }
}
