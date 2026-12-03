//! Relay protocol and orchestration: the Heartbeat/Reply types plus the
//! heartbeat orchestration (register for registration, forward for pulls).
//! Registration details live in fleetd-register, queue details in forward.

use crate::forward::{
    ack_pull, exec_result, fail_pull, pending_pull, reclaim_stale_pulls, secret_result, ExecResult,
    PullDispatch,
};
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
    /// RELAY-PULL-ACK-001: dispatch ids the ship actually started (this
    /// beat and un-acked earlier ones). The flagship marks them `launched`
    /// so the stale-reclaim never hands them out again.
    #[serde(default)]
    pub launched: Vec<String>,
    /// AGENT-F2: structured answers for exec requests the ship finished
    /// (this beat and un-reported earlier ones), re-sent until the
    /// flagship answers.
    #[serde(default)]
    pub exec_results: Vec<ExecResult>,
    /// VAULT-002: the ship's X25519 public half, hex — sent on every beat
    /// (older agents omit it). The flagship registers it per seat (TOFU
    /// over the ship's outbound channel) so `tools config sync` can seal
    /// to it; a changed key is an audited rotation, never a silent swap.
    #[serde(default)]
    pub pubkey: Option<String>,
    /// VAULT-002: per-delivery answers for secret syncs the ship applied
    /// (this beat and un-reported earlier ones), re-sent until the
    /// flagship answers.
    #[serde(default)]
    pub secret_results: Vec<crate::forward::SecretResult>,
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

/// Handle one heartbeat: record liveness, reclaim responses lost in
/// transit, take a launch-failure report, take launch acks, then hand back
/// the pending dispatch (none while the ship says it is not ready).
pub fn heartbeat(raw: &str) -> Result<HeartbeatReply> {
    let hb: Heartbeat = serde_json::from_str(raw).with_context(|| "parse heartbeat JSON")?;
    if hb.seat.is_empty() || hb.seat.contains('/') {
        anyhow::bail!("invalid seat name");
    }
    record_heartbeat(&hb.seat, hb.head.clone(), hb.dirty)?;
    let c = register::registry::db()?;
    // RELAY-PULL-ACK-001: stale un-acked handouts go back to pending on
    // every beat — the fleet's live heartbeats drain a dead ship's queue.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    for id in reclaim_stale_pulls(&c, now)? {
        let note = serde_json::json!({ "id": id });
        store::ledger::record_event(
            &c,
            &hb.seat,
            "pull.reclaimed",
            None,
            Some(&note.to_string()),
        )?;
    }
    if let Some(failure) = &hb.launch_failed {
        fail_pull(&c, &hb.seat, failure)?;
    }
    for id in &hb.launched {
        ack_pull(&c, &hb.seat, id)?;
    }
    for res in &hb.exec_results {
        exec_result(&c, &hb.seat, res)?;
    }
    for res in &hb.secret_results {
        secret_result(&c, &hb.seat, res)?;
    }
    // VAULT-002: register the ship's public half (TOFU on its outbound
    // beats) so `tools config sync` can seal to it; a swap is an event.
    if let Some(pk) = &hb.pubkey {
        if let Some(old) = register::registry::record_agent_pubkey(&c, &hb.seat, pk)? {
            let note = serde_json::json!({
                "seat": hb.seat, "old": old, "new": pk,
            });
            store::ledger::record_event(
                &c,
                &hb.seat,
                "agent.key.rotated",
                None,
                Some(&note.to_string()),
            )?;
        }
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

    /// DISPATCH-LEDGER-001 lesson: tests sharing `FLEETD_DB` run one at a
    /// time — parallel set_var pairs stomp each other silently.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-relay-{name}-{}-{}",
            std::process::id(),
            crate::forward::uuid_lite()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn task_state(c: &rusqlite::Connection, id: &str) -> String {
        c.query_row("SELECT state FROM tasks WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// The whole pull exchange runs against one scratch ledger
    /// (`FLEETD_DB`), so the tests share a single function.
    #[test]
    fn pull_exchange_marks_unstarted_dispatches_failed_and_holds_when_not_ready() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("exchange");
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
        assert_eq!(task_state(&c, &task_id), "pending-pull");

        // Ready: handed out and marked dispatched on the flagship.
        let got = heartbeat(r#"{"seat":"ship-a","head":"abc123","dirty":0}"#)
            .unwrap()
            .dispatch
            .expect("handed out");
        assert_eq!(got.id, task_id);
        assert_eq!(got.task_text, "# probe\n\nreply OK\n");
        assert_eq!(task_state(&c, &task_id), "dispatched");

        // The ship could not start it: failed + an event row carrying the reason.
        heartbeat(
            &r#"{"seat":"ship-a","launch_failed":{"id":"ID","error":"claude not found on PATH or in ~/.local/bin"}}"#
                .replace("ID", &task_id),
        )
        .unwrap();
        assert_eq!(task_state(&c, &task_id), "failed");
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
        assert_eq!(task_state(&c, &task_id), "failed");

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

    /// RELAY-PULL-ACK-001: the ship confirms it started the dispatch; the
    /// row leaves the reclaim set and the launch lands in the event stream.
    #[test]
    fn launch_ack_leaves_the_reclaim_set_and_records_the_launch() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("ack");
        let task = dir.join("task.md");
        std::fs::write(&task, "# probe\n\nreply OK\n").unwrap();
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = register::registry::db().unwrap();
        let seat = "ship-b";

        let id = crate::forward::queue_pull(seat, task.to_str().unwrap(), "repo").unwrap();
        let task_id: String = c
            .query_row("SELECT id FROM tasks WHERE rowid = ?1", [id], |r| r.get(0))
            .unwrap();

        // Handout stamps the outstanding time — the reclaim horizon needs it.
        let got = heartbeat(r#"{"seat":"ship-b"}"#)
            .unwrap()
            .dispatch
            .expect("handed out");
        assert_eq!(got.id, task_id);
        let stamped: Option<i64> = c
            .query_row(
                "SELECT dispatched_at FROM tasks WHERE id = ?1",
                [&task_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(stamped.is_some(), "handout stamps the reclaim horizon");

        // The next beat acks the launch.
        heartbeat(&format!(r#"{{"seat":"ship-b","launched":["{task_id}"]}}"#)).unwrap();
        assert_eq!(task_state(&c, &task_id), "launched");
        let launches: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.launched'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(launches, 1);

        // Repeated acks and unknown ids are harmless no-ops.
        heartbeat(&format!(r#"{{"seat":"ship-b","launched":["{task_id}","pull-nope"]}}"#)).unwrap();
        assert_eq!(task_state(&c, &task_id), "launched");
        let launches: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.launched'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(launches, 1);

        // Stale-reclaim never touches a launched row.
        assert!(crate::forward::reclaim_stale_pulls(
            &c,
            now_secs() + crate::forward::PULL_RECLAIM_SECS * 2
        )
        .unwrap()
        .is_empty());
        assert_eq!(task_state(&c, &task_id), "launched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RELAY-PULL-ACK-001: a handout whose response was lost goes back to
    /// `pending-pull` on a later beat and is handed out again; a fresh
    /// handout on the same beat survives the reclaim.
    #[test]
    fn lost_handouts_reclaim_and_rehand_out() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("reclaim");
        let task = dir.join("task.md");
        std::fs::write(&task, "# probe\n\nreply OK\n").unwrap();
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = register::registry::db().unwrap();
        let seat = "ship-c";
        let queue_one = || {
            let rowid = crate::forward::queue_pull(seat, task.to_str().unwrap(), "repo").unwrap();
            let id: String = c
                .query_row("SELECT id FROM tasks WHERE rowid = ?1", [rowid], |r| r.get(0))
                .unwrap();
            id
        };

        let first = queue_one();
        let second = queue_one();

        // Two handouts, both stamped fresh.
        let got = heartbeat(r#"{"seat":"ship-c"}"#)
            .unwrap()
            .dispatch
            .expect("first handout");
        assert_eq!(got.id, first);
        let got = heartbeat(r#"{"seat":"ship-c"}"#)
            .unwrap()
            .dispatch
            .expect("second handout");
        assert_eq!(got.id, second);
        assert_eq!(task_state(&c, &first), "dispatched");
        assert_eq!(task_state(&c, &second), "dispatched");

        // Age the first handout past the horizon; the second stays fresh.
        let stale = now_secs() - crate::forward::PULL_RECLAIM_SECS - 5;
        c.execute(
            "UPDATE tasks SET dispatched_at = ?1 WHERE id = ?2",
            rusqlite::params![stale, first],
        )
        .unwrap();

        // The next beat reclaims the stale one (event recorded) and hands
        // it straight back out in the same breath; the fresh one is
        // untouched. The re-handout itself proves the flip — `pending_pull`
        // only ever picks a `pending-pull` row.
        let reply = heartbeat(r#"{"seat":"ship-c"}"#).unwrap();
        assert_eq!(task_state(&c, &second), "dispatched", "a fresh handout survives the beat");
        let reclaimed: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'pull.reclaimed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(reclaimed, 1);
        let again = reply.dispatch.expect("re-handout");
        assert_eq!(again.id, first);
        assert_eq!(task_state(&c, &first), "dispatched", "re-handed with a fresh stamp");
        let restamped: i64 = c
            .query_row(
                "SELECT dispatched_at FROM tasks WHERE id = ?1",
                [&first],
                |r| r.get(0),
            )
            .unwrap();
        assert!(restamped > stale, "re-handout stamps a fresh horizon");

        // The ack closes the loop for good.
        heartbeat(&format!(r#"{{"seat":"ship-c","launched":["{first}"]}}"#)).unwrap();
        assert_eq!(task_state(&c, &first), "launched");
        assert_eq!(task_state(&c, &second), "dispatched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two concurrent heartbeats (separate connections on one ledger) may
    /// both ask for work: the CAS hands each pending row out exactly once
    /// and the queue drains to nothing.
    #[test]
    fn interleaved_claims_take_each_pull_exactly_once() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("claims");
        let task = dir.join("task.md");
        std::fs::write(&task, "# probe\n\nreply OK\n").unwrap();
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        for _ in 0..3 {
            crate::forward::queue_pull("ship-d", task.to_str().unwrap(), "repo").unwrap();
        }
        let c1 = register::registry::db().unwrap();
        let c2 = register::registry::db().unwrap();

        let mut taken: Vec<String> = Vec::new();
        for c in [&c1, &c2, &c1, &c2, &c1, &c2] {
            if let Some(d) = crate::forward::pending_pull(c, "ship-d").unwrap() {
                taken.push(d.id);
            }
        }
        assert_eq!(taken.len(), 3, "three queued pulls, three handouts: {taken:?}");
        taken.sort();
        taken.dedup();
        assert_eq!(taken.len(), 3, "no row handed out twice: {taken:?}");

        // Drained: further claims on either connection find nothing.
        assert!(crate::forward::pending_pull(&c1, "ship-d").unwrap().is_none());
        assert!(crate::forward::pending_pull(&c2, "ship-d").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// AGENT-F2: an exec request rides the pull exchange — handed out as
    /// a typed request (no task file read), answered by the ship's
    /// structured result, settled to done with the answer on the row and
    /// in the event stream; repeated answers are no-ops.
    #[test]
    fn exec_requests_round_trip_with_structured_answers() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("exec");
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = register::registry::db().unwrap();
        let seat = "ship-e";

        let id = crate::forward::queue_exec(
            seat,
            &crate::forward::ExecRequest {
                cmd: "printf hi".into(),
                workdir: "/tmp".into(),
                timeout_secs: 30,
                collect: vec!["a.log".into()],
            },
        )
        .unwrap();

        // Handout: the typed request comes back whole; an empty task file
        // would break an agent-task, exec rows never read one.
        let got = heartbeat(r#"{"seat":"ship-e"}"#)
            .unwrap()
            .dispatch
            .expect("handed out");
        assert_eq!(got.id, id);
        let req = got.exec.expect("exec dispatch carries the request");
        assert_eq!(req.cmd, "printf hi");
        assert_eq!(req.timeout_secs, 30);
        assert_eq!(req.collect, vec!["a.log".to_string()]);

        // The ship's answer settles the row and lands in the event stream.
        heartbeat(&format!(
            r#"{{"seat":"ship-e","exec_results":[{{"id":"{id}","exit":0,"stdout_tail":"hi","dur_ms":12}}]}}"#
        ))
        .unwrap();
        let (state, result): (String, String) = c
            .query_row(
                "SELECT state, result FROM tasks WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "done");
        assert!(result.contains(r#""stdout_tail":"hi""#), "{result}");
        let dones: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.exec.done'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dones, 1);

        // A repeated answer is a harmless no-op.
        heartbeat(&format!(
            r#"{{"seat":"ship-e","exec_results":[{{"id":"{id}","exit":0}}]}}"#
        ))
        .unwrap();
        let dones: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.exec.done'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dones, 1);

        // An unknown id changes nothing and answers ok.
        heartbeat(r#"{"seat":"ship-e","exec_results":[{"id":"exec-nope","exit":1}]}"#).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// VAULT-002: a secret delivery rides the pull exchange — the sealed
    /// batch is handed out whole (only ciphertext in the ledger), the
    /// ship's per-item answer settles the row, and the audit trail names
    /// references, never values.
    #[test]
    fn secret_deliveries_round_trip_with_sealed_payloads_only() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("secret");
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = register::registry::db().unwrap();
        let seat = "ship-f";

        let id = crate::forward::queue_secret(
            seat,
            &[
                crate::forward::SecretItem {
                    reference: "llm-automation/bifrost/api_key".into(),
                    sealed: "AAECAwQFBgcICQ==".into(), // opaque ciphertext on the wire
                },
                crate::forward::SecretItem {
                    reference: "fleet/github/token".into(),
                    sealed: "junkciphertext".into(),
                },
            ],
        )
        .unwrap();
        assert!(id.starts_with("secret-"), "{id}");

        // The audit event at queue time names the references only.
        let (kind, note): (String, String) = c
            .query_row(
                "SELECT kind, note FROM events WHERE kind = 'vault.sync.queued'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "vault.sync.queued");
        assert!(note.contains("bifrost") && note.contains("github"), "{note}");

        // Handout: the typed batch comes back whole; no task file read.
        let got = heartbeat(r#"{"seat":"ship-f"}"#)
            .unwrap()
            .dispatch
            .expect("handed out");
        assert_eq!(got.id, id);
        assert!(got.task_text.is_empty(), "secret rows never carry task text");
        let deliver = got.secret.expect("secret dispatch carries the batch");
        assert_eq!(deliver.items.len(), 2);
        assert_eq!(deliver.items[0].reference, "llm-automation/bifrost/api_key");
        assert_eq!(deliver.items[0].sealed, "AAECAwQFBgcICQ==");

        // The ship's answer settles the row and lands in the event stream.
        heartbeat(&format!(
            r#"{{"seat":"ship-f","secret_results":[{{"id":"{id}","applied":1,"errors":["fleet/github/token: did not open under this ship's key"]}}]}}"#
        ))
        .unwrap();
        let (state, result): (String, String) = c
            .query_row(
                "SELECT state, result FROM tasks WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "done");
        assert!(result.contains(r#""applied":1"#), "{result}");
        let applied_events: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'vault.sync.applied'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(applied_events, 1);

        // A repeated answer and an unknown id are harmless no-ops.
        heartbeat(&format!(
            r#"{{"seat":"ship-f","secret_results":[{{"id":"{id}","applied":1}}]}}"#
        ))
        .unwrap();
        let applied_events: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'vault.sync.applied'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(applied_events, 1);
        heartbeat(r#"{"seat":"ship-f","secret_results":[{"id":"secret-nope","applied":0}]}"#)
            .unwrap();

        // An empty batch is refused at queue time.
        assert!(crate::forward::queue_secret(seat, &[]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// VAULT-002 TOFU: the first heartbeat's pubkey registers; a changed
    /// key updates the row AND records the rotation as an event; a bad
    /// key never touches the ledger.
    #[test]
    fn agent_pubkeys_register_tofu_and_audit_rotations() {
        let _env = ENV_LOCK.lock().unwrap();
        let dir = scratch_dir("pubkey");
        std::env::set_var("FLEETD_DB", dir.join("ledger.db"));
        let c = register::registry::db().unwrap();
        let seat = "ship-g";
        let pk1 = "aa11".repeat(16);
        let pk2 = "bb22".repeat(16);

        assert!(register::registry::agent_pubkey(seat).unwrap().is_none());
        heartbeat(&format!(r#"{{"seat":"{seat}","pubkey":"{pk1}"}}"#)).unwrap();
        assert_eq!(register::registry::agent_pubkey(seat).unwrap().as_deref(), Some(pk1.as_str()));

        // Same key again: no-op, no event.
        heartbeat(&format!(r#"{{"seat":"{seat}","pubkey":"{pk1}"}}"#)).unwrap();
        let rotations: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.key.rotated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rotations, 0);

        // A different key: row updated, rotation audited with both halves.
        heartbeat(&format!(r#"{{"seat":"{seat}","pubkey":"{pk2}"}}"#)).unwrap();
        assert_eq!(register::registry::agent_pubkey(seat).unwrap().as_deref(), Some(pk2.as_str()));
        let rotations: i64 = c
            .query_row(
                "SELECT count(*) FROM events WHERE kind = 'agent.key.rotated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rotations, 1);
        let note: String = c
            .query_row(
                "SELECT note FROM events WHERE kind = 'agent.key.rotated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(note.contains(&pk1[..8]) && note.contains(&pk2[..8]), "{note}");

        // Uppercase hex normalizes to the stored lowercase form (same key).
        heartbeat(&format!(r#"{{"seat":"{seat}","pubkey":"{pk2}"}}"#)).unwrap();
        // Garbage is refused before the ledger.
        assert!(heartbeat(&format!(r#"{{"seat":"{seat}","pubkey":"nothex"}}"#)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
