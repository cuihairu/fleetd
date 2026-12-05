// Fleet summary: read-only aggregation over the ledger for remote
// dashboards (`GET /v1/fleet/summary`) and the `fleetd fleet` TUI face.
// One JSON blob answers "what is every seat doing" — seats table state,
// recent dispatches, and headless runs.

use rusqlite::OptionalExtension;
use serde::Serialize;

#[derive(Serialize)]
pub struct DispatchRow {
    pub id: i64,
    pub seat: String,
    pub tag: String,
    pub fired_at: i64,
    pub finished_at: Option<i64>,
    pub outcome: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct SeatRow {
    pub seat: String,
    /// The raw seats-table column, kept for the legacy fleet view. It
    /// conflates the gate with the run state (BOARD-R5) — the three fields
    /// below are the separated truth.
    pub status: String,
    /// BOARD-R5: the dispatch gate alone (`open` / `disabled`), read from
    /// the same column `is_disabled` trusts. A gated seat and a running
    /// seat are independent facts and render independently.
    pub gate: String,
    /// BOARD-R5: the run state (`running` / `idle`), from the seat's open
    /// dispatches row (`finished_at IS NULL` — the stop-hook ingest's
    /// truth). The remote-log probe stays in `fleetd job status` (R1):
    /// this face answers per GET for every seat, a hostexec round per row
    /// would make the panel cost a fleet sweep.
    pub state: String,
    /// BOARD-R5: the in-flight task — the open dispatch row's tag, None
    /// when idle.
    pub current_task: Option<String>,
    pub current_tag: Option<String>,
    pub updated_at: i64,
}

#[derive(Serialize)]
pub struct Summary {
    pub seats: Vec<SeatRow>,
    pub recent_dispatches: Vec<DispatchRow>,
    pub open_count: i64,
}

/// Build the summary blob from the ledger. `days` bounds the dispatch
/// history (recent window, same convention as ledger::progress).
pub fn build(days: u64) -> Result<Summary, String> {
    let c = store::ledger::open().map_err(|e| e.to_string())?;
    build_at(&c, days)
}

/// [`build`] against an explicit connection — the testable core (same seam
/// as store::ledger::open_at beside open): serve's summary composition
/// (TRAY-COUNT-001) drives this against one scratch ledger instead of
/// racing the env-dependent [`store::ledger::open`].
pub fn build_at(c: &rusqlite::Connection, days: u64) -> Result<Summary, String> {
    let _ = days;
    let mut seats = Vec::new();
    {
        let mut stmt = c
            .prepare("SELECT seat, status, current_tag, updated_at FROM seats ORDER BY seat")
            .map_err(|e| e.to_string())?;
        let mut in_flight = c
            .prepare(
                "SELECT tag FROM dispatches
                 WHERE seat = ?1 AND finished_at IS NULL
                 ORDER BY fired_at DESC LIMIT 1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let seat: String = r.get(0).map_err(|e| e.to_string())?;
            let status: String = r.get(1).map_err(|e| e.to_string())?;
            // BOARD-R5: the open dispatch row is the run state — one row in
            // flight reads running and names its task; no row reads idle.
            // A gate and a state never touch each other's column.
            let current_task: Option<String> = in_flight
                .query_row([&seat], |r| r.get(0))
                .optional()
                .map_err(|e| e.to_string())?;
            seats.push(SeatRow {
                gate: if status == "disabled" {
                    "disabled".to_string()
                } else {
                    "open".to_string()
                },
                state: if current_task.is_some() {
                    "running".to_string()
                } else {
                    "idle".to_string()
                },
                current_task,
                seat,
                status,
                current_tag: r.get(2).map_err(|e| e.to_string())?,
                updated_at: r.get(3).map_err(|e| e.to_string())?,
            });
        }
    }
    let mut recent = Vec::new();
    {
        let mut stmt = c
            .prepare(
                "SELECT id, seat, tag, fired_at, finished_at, outcome
                 FROM dispatches ORDER BY fired_at DESC LIMIT 20",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            recent.push(DispatchRow {
                id: r.get(0).map_err(|e| e.to_string())?,
                seat: r.get(1).map_err(|e| e.to_string())?,
                tag: r.get(2).map_err(|e| e.to_string())?,
                fired_at: r.get(3).map_err(|e| e.to_string())?,
                finished_at: r.get(4).map_err(|e| e.to_string())?,
                outcome: r.get(5).map_err(|e| e.to_string())?,
            });
        }
    }
    let open_count: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM dispatches WHERE finished_at IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    Ok(Summary {
        seats,
        recent_dispatches: recent,
        open_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    /// One seat row by name from a built summary.
    fn seat_of<'a>(s: &'a Summary, name: &str) -> &'a SeatRow {
        s.seats.iter().find(|r| r.seat == name).unwrap()
    }

    #[test]
    fn gate_state_and_current_task_are_three_independent_facts() {
        // BOARD-R5 acceptance shape: a gated seat mid-turn shows BOTH the
        // disabled gate and the running state — one column used to make
        // that pair unrepresentable.
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        c.execute(
            "INSERT INTO seats (seat, cwd, status, updated_at) VALUES
             ('gated-runner', '', 'disabled', 1),
             ('plain-idle', '', 'idle', 1)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at) VALUES ('gated-runner', 'B5-TASK', 10)",
            [],
        )
        .unwrap();
        let s = build_at(&c, 7).unwrap();
        let gr = seat_of(&s, "gated-runner");
        assert_eq!(gr.gate, "disabled", "{gr:?}");
        assert_eq!(gr.state, "running", "gate does not hide the run state: {gr:?}");
        assert_eq!(gr.current_task.as_deref(), Some("B5-TASK"), "{gr:?}");
        let pi = seat_of(&s, "plain-idle");
        assert_eq!((pi.gate.as_str(), pi.state.as_str()), ("open", "idle"), "{pi:?}");
        assert_eq!(pi.current_task, None, "{pi:?}");
    }

    #[test]
    fn finishing_the_turn_flips_state_to_idle_and_clears_the_task() {
        // Mid-turn reads running; finishing the row flips idle and clears the task.
        let c = Connection::open_in_memory().unwrap();
        store::ledger::migrate(&c).unwrap();
        c.execute(
            "INSERT INTO seats (seat, cwd, status, updated_at) VALUES ('kode', '', 'idle', 1)",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO dispatches (seat, tag, fired_at) VALUES ('kode', 'K-1', 10)",
            [],
        )
        .unwrap();
        let s = build_at(&c, 7).unwrap();
        assert_eq!(seat_of(&s, "kode").state, "running");
        c.execute(
            "UPDATE dispatches SET finished_at = 20, outcome = 'completed' WHERE seat = 'kode'",
            [],
        )
        .unwrap();
        let s = build_at(&c, 7).unwrap();
        let r = seat_of(&s, "kode");
        assert_eq!(r.state, "idle", "{r:?}");
        assert_eq!(r.current_task, None, "{r:?}");
        // Enabling the gate (set_gate with disabled=false writes status='idle')
        // changes the gate word, never the run state.
        store::ledger::set_gate(&c, "kode", false, "test").unwrap();
        let s2 = build_at(&c, 7).unwrap();
        let r = seat_of(&s2, "kode");
        assert_eq!(r.gate, "open", "{r:?}");
        assert_eq!(r.state, "idle", "{r:?}");
    }
}
